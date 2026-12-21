//! Rebuild boundaries from raw observations, so late arrivals and deletions
//! cannot leave behind a stale partition. Each interval is (start, end].
use super::{ingest::Id, Result, DAY};
use rusqlite::{params, Connection};

pub const RULE: i64 = 4;
pub const WEEK: i64 = 10080;
pub const MIN_SIMILAR: usize = 3;
pub const MIN_DATES: usize = 2;
pub const MIX_LIMIT: f64 = 0.15;
pub const MAJOR: f64 = 0.10;
pub const UNCORROBORATED: f64 = 0.15;
pub const INPUT_RATIO: (f64, f64) = (0.67, 1.50);
pub const STALE_MS: i64 = 2 * 60 * 60 * 1000;
pub const TARGET: f64 = 10.0;
pub const MIN_A: f64 = 5.0;
pub const COMPARISON_DAYS: [u32; 3] = [7, 14, 28];
const MAX_COMPARISON_DAYS: u32 = COMPARISON_DAYS[COMPARISON_DAYS.len() - 1];
pub const DEFAULT_COMPARISON_DAYS: u32 = MAX_COMPARISON_DAYS;
const MAX_SPAN: i64 = 7 * DAY;
const JITTER: i64 = 120_000;

pub fn comparison_days(value: u32) -> u32 {
    if COMPARISON_DAYS.contains(&value) {
        value
    } else {
        DEFAULT_COMPARISON_DAYS
    }
}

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
    // Includes successful polls that returned only a non-weekly window.
    pub previous_live_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gap {
    Missing,
    External,
    Unsynced,
}

#[derive(Debug, Clone, Copy)]
pub struct Period {
    pub start: Point,
    pub end: Point,
    pub current: bool,
    pub gap: Option<Gap>,
    pub regular: bool,
    pub boundary: Boundary,
    pub epoch_start: i64,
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

// A rollout may briefly repeat an older percentage between two equal
// live readings. Only skip the isolated log point, never alter a live
// reading or bridge an unobserved interval. The slice ends at as_of.
fn isolated_log_dip(
    epoch: Point,
    before: Point,
    data: &[Point],
    i: usize,
    gaps: &[GapSpan],
) -> bool {
    let log = data[i];
    if !before.live || log.live || before.at >= log.at || !same_deadline(before, log) {
        return false;
    }
    // Earlier one-step echoes may already have been skipped by the log-only
    // rule. Do not use them to turn several reversals into a single dip.
    if data[..i]
        .iter()
        .rev()
        .take_while(|p| p.at > before.at)
        .any(|p| p.used != before.used)
    {
        return false;
    }
    let Some(after) = data[i + 1..]
        .iter()
        .take_while(|&&p| {
            p.at - before.at <= JITTER
                && p.at < before.reset.min(log.reset)
                && p.used == before.used
                && same_deadline(epoch, p)
                && same_deadline(before, p)
                && same_deadline(log, p)
        })
        .find(|p| p.live)
    else {
        return false;
    };
    log.at < after.at
        && after.previous_live_at == Some(before.at)
        && !gaps
            .iter()
            .any(|&(a, b, _)| b >= before.at && a <= after.at)
}

fn epochs(data: &[Point], gaps: &[GapSpan]) -> Vec<(Boundary, Vec<Point>)> {
    let mut groups: Vec<(Boundary, Vec<Point>)> = Vec::new();
    for (i, &p) in data.iter().enumerate() {
        let boundary = if let Some((_, group)) = groups.last() {
            let prev = group[group.len() - 1];
            if !same_deadline(group[0], p) {
                if p.at.saturating_add(JITTER) >= prev.reset && p.reset > prev.reset {
                    Boundary::Reset
                } else {
                    Boundary::Discontinuity
                }
            } else if p.used < prev.used {
                if isolated_log_dip(group[0], prev, data, i, gaps) {
                    continue;
                }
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

type GapSpan = (i64, i64, Gap);

// Generate each endpoint at most once. The regular partition is fixed before
// examining output. Additional candidates may move a rejected historical end
// back one observed level. The caller never accepts overlapping references.
fn candidates(data: &[Point], gaps: &[GapSpan], days: u32) -> Vec<Period> {
    let mut periods = Vec::new();
    let mut earliest = 0;
    for (boundary, group) in epochs(data, gaps).into_iter().rev() {
        let mut end_ix = group.len() - 1;
        let mut next_regular = end_ix;
        loop {
            let current = periods.is_empty();
            let end = group[end_ix];
            let limit = earliest.max(end.at - MAX_SPAN);
            let prefix = &group[..=end_ix];
            let eligible = prefix.partition_point(|p| end.used - p.used >= TARGET);
            let start_ix = eligible
                .saturating_sub(1)
                .max(prefix.partition_point(|p| p.at < limit));
            if start_ix > end_ix {
                break;
            }
            let start = group[start_ix];
            if !current && end.used - start.used < TARGET {
                break;
            }
            if current {
                // A and the current 10pt interval do not depend on the baseline.
                // Apply this cutoff to both regular and shifted references.
                earliest = start.at - i64::from(days) * DAY;
            }
            let regular = end_ix == next_regular;
            if regular {
                next_regular = start_ix;
            }
            let gap = gaps
                .iter()
                .find(|&&(a, b, _)| b > start.at && a <= end.at)
                .map(|g| g.2);
            periods.push(Period {
                start,
                end,
                current,
                regular,
                gap,
                boundary,
                epoch_start: group[0].at,
            });
            if current {
                if start_ix == 0 {
                    break;
                }
                end_ix = start_ix;
            } else {
                let lower = prefix.partition_point(|p| p.used < end.used);
                if lower == 0 {
                    break;
                }
                end_ix = lower - 1;
            }
        }
    }
    periods
}

#[derive(Default)]
pub(crate) struct Timeline {
    data: Vec<Point>,
    invalid: Vec<GapSpan>,
}

impl Timeline {
    pub fn read(
        &mut self,
        db: &Connection,
        account: Id,
        plan: &str,
        as_of: i64,
        after: Option<i64>,
        days: u32,
    ) -> Result<Vec<Period>> {
        let minutes = WEEK;
        // Keep enough quota points for the longest selectable baseline plus
        // the current interval. Widening the baseline can reuse this timeline.
        let since = as_of - i64::from(MAX_COMPARISON_DAYS) * DAY - MAX_SPAN;
        let mut from = after.map_or(since, |t| since.max(t.saturating_add(1)));
        let mut cutoff = since;
        // A change can be observed even if that plan exposes only a short
        // window. Check every known contract and every live account.
        let switched: Option<i64> = db.query_row(
            "SELECT max(at_ms) FROM quota_observations
             WHERE source='live' AND at_ms BETWEEN ?2 AND ?3
               AND account<>?1",
            params![account, from, as_of],
            |r| r.get(0),
        )?;
        let other_plan: Option<i64> = db.query_row(
            "SELECT max(at_ms) FROM quota_observations
             WHERE account=?1 AND at_ms BETWEEN ?2 AND ?3 AND plan<>?4",
            params![account, from, as_of, plan],
            |r| r.get(0),
        )?;
        if let Some(at) = switched.max(other_plan) {
            cutoff = cutoff.max(at.saturating_add(1));
        }
        from = from.max(cutoff);
        self.data.retain(|p| p.at >= cutoff);
        self.invalid.retain(|g| g.1 >= cutoff);
        let mut query = db.prepare_cached(
            "SELECT at_ms,used,reset_ms,step,source='live',conflict,plan,
                CASE WHEN source='live' THEN (
                    SELECT max(prev.at_ms) FROM quota_observations prev
                    WHERE prev.source='live' AND prev.at_ms < q.at_ms
                ) END
             FROM quota_observations q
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
                    previous_live_at: r.get(7)?,
                },
                r.get::<_, bool>(5)?,
                r.get::<_, Option<String>>(6)?,
            ))
        })?;
        let data = &mut self.data;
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
                    self.invalid.push((p.at, p.at, Gap::Missing));
                }
                continue;
            }
            // Repeated log echoes are not independent endpoint measurements.
            if !p.live
                && data
                    .last()
                    .is_some_and(|prev| prev.used == p.used && prev.reset == p.reset)
            {
                continue;
            }
            data.push(p);
        }

        let mut gaps = self.invalid.clone();
        let mut stmt=db.prepare_cached("SELECT start_ms,end_ms,reason FROM gaps WHERE end_ms>=?2 AND start_ms<=?3 AND (account=?1 OR account=zeroblob(16))
        UNION ALL SELECT start_ms,end_ms,'Erased' FROM exclusions WHERE end_ms>=?2 AND start_ms<=?3")?;
        for row in stmt.query_map(params![account, cutoff, as_of], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                match r.get::<_, String>(2)?.as_str() {
                    "External" => Gap::External,
                    "Unsynced" => Gap::Unsynced,
                    _ => Gap::Missing,
                },
            ))
        })? {
            gaps.push(row?);
        }
        Ok(candidates(data, &gaps, days))
    }
}

#[cfg(test)]
fn partition(data: &[Point], gaps: &[(i64, i64)]) -> Vec<Period> {
    candidates(
        data,
        &gaps
            .iter()
            .map(|&(a, b)| (a, b, Gap::Missing))
            .collect::<Vec<_>>(),
        DEFAULT_COMPARISON_DAYS,
    )
    .into_iter()
    .filter(|p| p.regular)
    .collect()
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
            previous_live_at: None,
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
        let sections = epochs(&rows, &[]);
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
        assert_eq!(epochs(&grant, &[])[1].0, Boundary::Recovery);
        let ranges = partition(
            &[p(0, 3, DAY), p(1, 19, DAY), p(2, 30, DAY), p(3, 32, DAY)],
            &[(1, 1)],
        );
        assert_eq!(ranges[0].pt(), 13.);
        assert_eq!(ranges[1].pt(), 16.);
        assert!(ranges[0].gap.is_none() && ranges[1].gap.is_some());
        assert_eq!(ranges[0].start.at, ranges[1].end.at);
    }

    #[test]
    fn only_an_isolated_log_dip_between_equal_live_points_is_ignored() {
        let log = |at, used| Point {
            live: false,
            ..p(at, used, DAY)
        };
        let next_live = |at, used, reset| Point {
            previous_live_at: Some(1000),
            ..p(at, used, reset)
        };
        let rows = [
            p(0, 30, DAY),
            p(1000, 32, DAY),
            log(2000, 29),
            log(3000, 32),
            next_live(1000 + JITTER, 32, DAY),
            p(2 * JITTER, 40, DAY),
        ];
        let latest = partition(&rows, &[])[0];
        assert_eq!((latest.start.at, latest.pt()), (0, 10.));
        // The following log is not proof, and no future live point is used.
        assert_eq!(epochs(&rows[..4], &[]).len(), 2);
        assert_eq!(epochs(&rows, &[(1500, 1600, Gap::Missing)]).len(), 2);
        let mut drift = rows;
        drift[0].reset -= JITTER;
        drift[4].reset += 1;
        assert_eq!(epochs(&drift, &[])[1].0, Boundary::Recovery);
        let mut multiple = rows.to_vec();
        multiple.splice(2..2, [log(1100, 31), log(1200, 32)]);
        assert_eq!(epochs(&multiple, &[])[1].0, Boundary::Recovery);
        for (index, replacement) in [
            (1, log(1000, 32)),
            (2, p(2000, 29, DAY)),
            (3, log(3000, 30)),
            (4, next_live(1000 + JITTER + 1, 32, DAY)),
            (4, next_live(1000 + JITTER, 31, DAY)),
            (4, next_live(1000 + JITTER, 33, DAY)),
            (4, next_live(1000 + JITTER, 32, 2 * DAY)),
        ] {
            let mut changed = rows;
            changed[index] = replacement;
            assert_eq!(epochs(&changed, &[])[1].0, Boundary::Recovery);
        }
    }

    #[test]
    fn cached_reversals_need_proof_and_live_recoveries_are_kept() {
        let mut rows = [p(0, 10, DAY), p(1, 9, DAY), p(2, 10, DAY), p(3, 20, DAY)];
        assert_eq!(epochs(&rows, &[]).len(), 2);
        rows.iter_mut().for_each(|r| r.live = false);
        assert_eq!(epochs(&rows[..2], &[]).len(), 2);
        assert_eq!(epochs(&rows, &[]).len(), 1);
        assert_eq!(partition(&rows, &[])[0].start.at, 0);
    }
}
