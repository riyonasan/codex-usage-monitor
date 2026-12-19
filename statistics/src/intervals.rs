//! Rebuild boundaries from raw observations, so late arrivals and deletions
//! cannot leave behind a stale partition. Each interval is (start, end].
use super::{ingest::Id, Result, DAY};
use rusqlite::{params, Connection};

pub const RULE: i64 = 1;
pub const TARGET: f64 = 10.0;
pub const MIN_A: f64 = 5.0;
pub const DAYS: i64 = 28;
const MAX_SPAN: i64 = 7 * DAY;
const JITTER: i64 = 120_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boundary {
    First,
    Reset,
    Recovery,
    Discontinuity,
}

#[derive(Debug, Clone, Copy)]
pub struct Point {
    pub at: i64,
    pub used: f64,
    pub reset: i64,
    pub step: f64,
    pub live: bool,
}

#[derive(Debug, Clone)]
pub struct Period {
    pub start: Point,
    pub end: Point,
    pub current: bool,
    pub gap: bool,
    pub boundary: Boundary,
}

impl Period {
    pub fn pt(&self) -> f64 {
        self.end.used - self.start.used
    }
    pub fn error(&self) -> f64 {
        (self.start.step + self.end.step) / 2.0
    }
}

fn same_deadline(a: Point, b: Point) -> bool {
    a.reset.abs_diff(b.reset) <= JITTER as u64
}

fn epochs(data: &[Point]) -> Vec<(Boundary, Vec<Point>)> {
    let mut groups: Vec<(Boundary, Vec<Point>)> = Vec::new();
    for (i, &p) in data.iter().enumerate() {
        let boundary = if let Some((_, group)) = groups.last() {
            let prev = group[group.len() - 1];
            if !same_deadline(group[0], p) {
                if p.at + JITTER >= prev.reset && p.reset > prev.reset {
                    Boundary::Reset
                } else {
                    Boundary::Discontinuity
                }
            } else if p.used < prev.used {
                // Simultaneous streams can re-emit a cached, one-step older
                // value. Only skip it after corroboration, never forecast a
                // rebound, and never smooth a live recovery.
                if !p.live
                    && prev.used - p.used <= p.step
                    && data[i + 1..]
                        .iter()
                        .take_while(|n| {
                            n.at - p.at <= JITTER
                                && same_deadline(p, **n)
                                && !n.live
                                && n.used >= p.used
                        })
                        .any(|n| n.used >= prev.used)
                {
                    continue;
                }
                Boundary::Recovery
            } else {
                if p.live || prev.used != p.used {
                    if let Some((_, last)) = groups.last_mut() {
                        last.push(p);
                    }
                }
                continue;
            }
        } else {
            Boundary::First
        };
        groups.push((boundary, vec![p]));
    }
    groups
}

fn partition(data: &[Point], gaps: &[(i64, i64)]) -> Vec<Period> {
    let mut periods = Vec::new();
    let mut earliest = 0;
    for (boundary, group) in epochs(data).into_iter().rev() {
        let mut end_index = group.len() - 1;
        loop {
            let current = periods.is_empty();
            let end = group[end_index];
            let limit = earliest.max(end.at - MAX_SPAN);
            let mut j = end_index;
            while j > 0 && group[j - 1].at >= limit && end.used - group[j].used < TARGET {
                j -= 1;
            }
            let start = group[j];
            if !current && end.used - start.used < TARGET {
                break;
            }
            if current {
                earliest = start.at - DAYS * DAY;
            }
            let gap = gaps.iter().any(|&(a, b)| b > start.at && a <= end.at);
            periods.push(Period {
                start,
                end,
                current,
                gap,
                boundary,
            });
            if j == 0 {
                break;
            }
            end_index = j;
        }
    }
    periods
}

pub(crate) fn read(
    db: &Connection,
    account: Id,
    minutes: i64,
    plan: &str,
    as_of: i64,
) -> Result<Vec<Period>> {
    // Changing account in the live provider, or changing the known plan,
    // separates baselines even when the same account later returns.
    let since = as_of - (DAYS + 7) * DAY;
    let mut from = since;
    for (sql,args) in [
        ("SELECT max(at_ms) FROM quota_observations WHERE source='live' AND account<>?1 AND at_ms BETWEEN ?2 AND ?3",params![account,since,as_of]),
        ("SELECT max(at_ms) FROM quota_observations WHERE account=?1 AND at_ms BETWEEN ?2 AND ?3 AND minutes=?4 AND plan IS NOT NULL AND plan<>?5",params![account,since,as_of,minutes,plan])
    ]{
        let boundary:Option<i64>=db.query_row(sql,args,|row|row.get(0))?;
        if let Some(at)=boundary{from=from.max(at+1);}
    }
    let mut query = db.prepare_cached(
        "SELECT at_ms,used,reset_ms,step,source='live',conflict,plan FROM quota_observations
        WHERE account=?1 AND minutes=?2 AND at_ms BETWEEN ?3 AND ?4 ORDER BY at_ms,source",
    )?;
    let rows = query.query_map(params![account, minutes, from, as_of], |r| {
        Ok((
            Point {
                at: r.get(0)?,
                used: r.get(1)?,
                reset: r.get::<_, Option<i64>>(2)?.unwrap_or_default(),
                step: r.get(3)?,
                live: r.get(4)?,
            },
            r.get::<_, bool>(5)?,
            r.get::<_, Option<String>>(6)?,
        ))
    })?;
    let mut data: Vec<Point> = Vec::new();
    let mut gaps = Vec::new();
    for row in rows {
        let (p, conflict, source_plan) = row?;
        if data.last().is_some_and(|old| old.at == p.at && old.live) {
            continue;
        }
        if conflict
            || p.reset <= p.at
            || p.reset > p.at + minutes * 60_000 + JITTER
            || source_plan.as_deref() != Some(plan)
        {
            if p.live || conflict {
                gaps.push((p.at, p.at));
            }
            continue;
        }
        data.push(p);
    }
    let mut stmt=db.prepare_cached("SELECT start_ms,end_ms FROM gaps WHERE end_ms>=?2 AND start_ms<=?3 AND (account=?1 OR account=zeroblob(16))
        UNION ALL SELECT start_ms,end_ms FROM exclusions WHERE end_ms>=?2 AND start_ms<=?3")?;
    for row in stmt.query_map(params![account, from, as_of], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })? {
        gaps.push(row?);
    }
    Ok(partition(&data, &gaps))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn p(t: i64, n: i64, r: i64) -> Point {
        Point {
            at: t,
            used: n as f64,
            reset: r,
            step: 1.,
            live: true,
        }
    }
    #[test]
    fn t7_boundaries_and_actual_points() {
        let rows = [
            p(1, 40, DAY),
            p(2, 41, DAY),
            p(DAY, 3, 8 * DAY),
            p(DAY + 1000, 5, 8 * DAY),
        ];
        let sections = epochs(&rows);
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[1].0, Boundary::Reset);
        let consumed: Vec<_> = sections
            .iter()
            .map(|(_, v)| v.last().unwrap().used - v[0].used)
            .collect();
        assert_eq!(consumed, [1., 2.]);
        let mut grant = rows;
        grant[2] = p(3, 3, DAY);
        grant[3] = p(4, 5, DAY);
        assert_eq!(epochs(&grant)[1].0, Boundary::Recovery);
        let ranges = partition(
            &[p(0, 3, DAY), p(1, 19, DAY), p(2, 30, DAY), p(3, 32, DAY)],
            &[(1, 1)],
        );
        assert_eq!(ranges[0].pt(), 13.);
        assert_eq!(ranges[1].pt(), 16.);
        assert!(!ranges[0].gap && ranges[1].gap);
        assert_eq!(ranges[0].start.at, ranges[1].end.at);
    }

    #[test]
    fn cached_reversals_need_proof_and_live_recoveries_are_kept() {
        let mut rows = [p(0, 10, DAY), p(1, 9, DAY), p(2, 10, DAY), p(3, 20, DAY)];
        assert_eq!(epochs(&rows).len(), 2);
        rows.iter_mut().for_each(|r| r.live = false);
        assert_eq!(epochs(&rows[..2]).len(), 2);
        assert_eq!(epochs(&rows).len(), 1);
        assert_eq!(partition(&rows, &[])[0].start.at, 0);
    }
}
