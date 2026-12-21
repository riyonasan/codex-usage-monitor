//! Efficiency uses the shared weekly percentage as the denominator. Never
//! distribute that denominator across models or add token_count to responses.
use crate::{
    ingest::{Id, UNKNOWN_ACCOUNT},
    intervals::*,
    store, Result, DAY,
};
use rusqlite::{params, Connection};
use std::collections::{BTreeMap, BTreeSet};

#[cfg(test)]
pub(crate) mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Hold {
    #[default]
    Waiting,
    Stale,
    Measuring,
    Gap,
    Unsynced,
    External,
    Unobserved,
    ZeroOutput,
    Settings,
    Charge,
    Inputs,
    FewMatches,
    FewDays,
    ZeroBaseline,
    Ready,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Rate {
    pub value: f64,
    pub low: f64,
    pub high: f64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Snapshot {
    pub start: i64,
    pub end: i64,
    pub expires: i64,
    pub pt: f64,
    pub measured: Option<Rate>,
    pub overall: Option<Rate>,
    pub adjusted: Option<Rate>,
    pub hold: Hold,
    pub references: usize,
    pub matched: usize,
    pub dates: usize,
    pub provisional: bool,
    pub unclassified: bool,
    pub sparse: bool,
    pub shifted: bool,
    pub last_match: Option<(i64, Rate, bool)>,
    pub min_mix: Option<f64>,
    pub rejected_mix: usize,
    pub rejected_major: usize,
    pub rejected_inputs: usize,
    pub rejected_quality: usize,
}

impl Snapshot {
    pub fn at(self, now: i64) -> Self {
        if self.end != 0 && (now < self.end || now >= self.expires) {
            Self {
                hold: Hold::Stale,
                ..Self::default()
            }
        } else {
            self
        }
    }
}

type Mix = (Option<String>, Option<String>, Option<String>, Option<bool>);

#[derive(Default)]
struct Usage {
    rows: usize,
    output: u128,
    unclassified: u128,
    unsupported: u128,
    missing_settings: u128,
    fresh: u128,
    cached: u128,
    missing_inputs: bool,
    conflict: bool,
    mix: BTreeMap<Mix, u128>,
}
impl Usage {
    fn load(
        db: &Connection,
        account: Id,
        start: i64,
        end: i64,
        include_unknown: bool,
    ) -> Result<Self> {
        let mut stmt = db.prepare_cached(
            "SELECT charge,role,plan_echo,output,input,cached,model,effort,tier,persistent,conflict
            FROM usage_events WHERE account=?1 AND at_ms>?2 AND at_ms<=?3",
        )?;
        let mut rows = stmt.query(params![account, start, end])?;
        let mut result = Self::default();
        while let Some(r) = rows.next()? {
            if r.get::<_, bool>(10)? {
                result.conflict = true;
                continue;
            }
            let output = u128::try_from(r.get::<_, i64>(3)?).map_err(|_| crate::Fault::Storage)?;
            match r.get::<_, String>(0)?.as_str() {
                "Included" => {}
                "Unknown" => {
                    result.unclassified += output;
                    if !include_unknown
                        || !r.get::<_, bool>(2)?
                        || r.get::<_, String>(1)? == "Guardian"
                    {
                        result.unsupported += output;
                    }
                    if !include_unknown {
                        continue;
                    }
                }
                _ => continue, // Confirmed free or outside this quota.
            }
            result.rows += 1;
            result.output += output;
            let group: Mix = (r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?);
            if group.0.is_none() || group.1.is_none() || group.2.is_none() || group.3.is_none() {
                result.missing_settings += output;
            }
            *result.mix.entry(group).or_default() += output;
            match (r.get::<_, Option<i64>>(4)?, r.get::<_, Option<i64>>(5)?) {
                (Some(input), Some(hit)) if hit >= 0 && input >= hit => {
                    result.fresh += (input - hit) as u128;
                    result.cached += hit as u128;
                }
                _ => result.missing_inputs = true,
            }
        }
        Ok(result)
    }

    fn merge(&mut self, other: &Self) {
        self.rows += other.rows;
        self.output += other.output;
        self.unclassified += other.unclassified;
        self.unsupported += other.unsupported;
        self.missing_settings += other.missing_settings;
        self.fresh += other.fresh;
        self.cached += other.cached;
        self.missing_inputs |= other.missing_inputs;
        self.conflict |= other.conflict;
        for (k, v) in &other.mix {
            *self.mix.entry(k.clone()).or_default() += v;
        }
    }

    fn quality(&self, period: Period) -> Hold {
        match period.gap {
            Some(Gap::External) => return Hold::External,
            Some(Gap::Unsynced) => return Hold::Unsynced,
            Some(Gap::Missing) => return Hold::Gap,
            None => {}
        }
        if self.conflict {
            return Hold::Gap;
        }
        if period.pt() <= period.error() || period.pt() < MIN_A {
            return Hold::Measuring;
        }
        if self.rows == 0 {
            return if self.unclassified > 0 {
                Hold::Charge
            } else {
                Hold::Unobserved
            };
        }
        if period.pt() < TARGET {
            return Hold::Measuring;
        }
        if self.output == 0 {
            return Hold::ZeroOutput;
        }
        if self.missing_settings as f64 >= MAJOR * self.output as f64 {
            return Hold::Settings;
        }
        if self.unsupported as f64 >= UNCORROBORATED * self.output as f64 {
            return Hold::Charge;
        }
        if self.missing_inputs {
            return Hold::Inputs;
        }
        Hold::Ready
    }

    #[cfg(test)]
    fn comparable(&self, other: &Self) -> bool {
        self.matches(other, &mut Snapshot::default())
    }

    fn matches(&self, other: &Self, diagnostics: &mut Snapshot) -> bool {
        let current = self.output as f64;
        let past = other.output as f64;
        if current <= 0. || past <= 0. {
            return false;
        }
        let mut overlap = 0.;
        let mut missing = false;
        for (group, output) in &self.mix {
            let share = *output as f64 / current;
            let other_share = other.mix.get(group).copied().unwrap_or_default() as f64 / past;
            if share >= MAJOR && other_share == 0. {
                missing = true;
            }
            overlap += share.min(other_share);
        }
        // For distributions summing to 1, half L1 = 1 - sum of minima.
        let distance = (1. - overlap).max(0.);
        diagnostics.min_mix = Some(diagnostics.min_mix.unwrap_or(distance).min(distance));
        if distance > MIX_LIMIT + 1e-12 {
            diagnostics.rejected_mix += 1;
            return false;
        }
        if missing {
            diagnostics.rejected_major += 1;
            return false;
        }
        let pass = [(self.fresh, other.fresh), (self.cached, other.cached)]
            .into_iter()
            .all(|(a, b)| {
                if a == 0 || b == 0 {
                    return a == b;
                }
                let ratio = (b as f64 / past) / (a as f64 / current);
                ratio >= INPUT_RATIO.0 - 1e-12 && ratio <= INPUT_RATIO.1 + 1e-12
            });
        if !pass {
            diagnostics.rejected_inputs += 1;
        }
        pass
    }
}

struct Sample {
    range: Period,
    usage: Usage,
    quality: Hold,
}
impl Sample {
    fn measured(&self) -> bool {
        self.range.gap.is_none()
            && self.range.pt() >= MIN_A
            && self.range.pt() > self.range.error()
            && self.usage.rows > 0
            && !self.usage.conflict
    }
    fn sparse(&self) -> bool {
        !self.range.start.live || !self.range.end.live
    }
}

#[derive(Default)]
struct Reference {
    pt: f64,
    output: u128,
    error: f64,
    dates: BTreeSet<i64>,
    ends: BTreeSet<i64>,
    latest_start: Option<i64>,
    sparse: bool,
    provisional: bool,
}
impl Reference {
    fn push(&mut self, s: &Sample) {
        let r = s.range;
        self.pt += r.pt();
        self.output += s.usage.output;
        self.error += r.error();
        // Walk newest to oldest. A shared endpoint contributes once with
        // each sign within this sum, and therefore cancels exactly.
        if self.latest_start == Some(r.end.at) {
            self.error -= r.end.step;
        }
        self.latest_start = Some(r.start.at);
        self.dates.insert(r.end.at.div_euclid(DAY));
        self.ends.insert(r.end.at);
        self.sparse |= s.sparse();
        self.provisional |= s.usage.unclassified > 0;
    }
    fn enough(&self) -> bool {
        self.ends.len() >= MIN_SIMILAR && self.dates.len() >= MIN_DATES
    }
    fn index(&self, current: Rate) -> Option<Rate> {
        if self.output == 0 || self.pt <= self.error {
            return None;
        }
        let per = 100. / self.output as f64;
        Some(Rate {
            value: current.value * self.pt * per,
            low: current.low * (self.pt - self.error) * per,
            high: current.high * (self.pt + self.error) * per,
        })
    }
}

fn compare(samples: &[Sample], include_unknown: bool, allow_shift: bool) -> (Snapshot, Reference) {
    let current = &samples[0];
    let r = current.range;
    let mut out = Snapshot {
        start: r.start.at,
        end: r.end.at,
        pt: r.pt(),
        expires: r.end.reset.min(r.end.at.saturating_add(STALE_MS)),
        hold: current.quality,
        provisional: r.pt() < TARGET || (include_unknown && current.usage.unclassified > 0),
        sparse: current.sparse(),
        ..Snapshot::default()
    };
    let mut normal = Reference::default();
    let mut fixed = Reference::default();
    let mut eligible = Vec::new();
    for past in &samples[1..] {
        if past.range.regular && past.measured() {
            normal.push(past);
        }
        if past.quality != Hold::Ready {
            out.rejected_quality += 1;
            continue;
        }
        if current.quality != Hold::Ready || !current.usage.matches(&past.usage, &mut out) {
            continue;
        }
        if past.range.regular {
            fixed.push(past);
        }
        eligible.push(past);
    }
    // First keep every accepted fixed interval. Only search gaps not already
    // occupied by a match, newest first, never by the resulting index.
    let mut reference = fixed;
    if allow_shift && !reference.enough() {
        let mut extra = Reference::default();
        let mut reserved = eligible.iter().filter(|s| s.range.regular).peekable();
        for past in &eligible {
            if past.range.regular {
                reserved.next();
            } else if past.range.end.at > extra.latest_start.unwrap_or(r.start.at)
                || reserved
                    .peek()
                    .is_some_and(|s| s.range.end.at > past.range.start.at)
            {
                continue;
            }
            extra.push(past);
        }
        if extra.ends.len() > reference.ends.len() {
            out.shifted = true;
            reference = extra;
        }
    }
    // A fixed interval can block two adjacent matches. Earliest finishes
    // leave maximal room for a final match, and the latest compatible
    // finish maximizes date coverage. Never rank by the resulting rate.
    if allow_shift && !reference.enough() && eligible.len() >= MIN_SIMILAR {
        let mut packed: Vec<&Sample> = Vec::new();
        for &candidate in eligible.iter().rev() {
            if packed
                .last()
                .is_none_or(|prev| prev.range.end.at <= candidate.range.start.at)
            {
                packed.push(candidate);
            }
        }
        if packed.len() >= MIN_SIMILAR {
            if packed.first().unwrap().range.end.at.div_euclid(DAY)
                == packed.last().unwrap().range.end.at.div_euclid(DAY)
            {
                let cutoff = packed[MIN_SIMILAR - 2].range.end.at;
                if let Some(&last) = eligible.iter().find(|s| s.range.start.at >= cutoff) {
                    packed.retain(|s| s.range.end.at <= last.range.start.at);
                    packed.push(last);
                }
            }
            let mut retry = Reference::default();
            for s in packed.into_iter().rev() {
                retry.push(s);
            }
            if retry.enough() {
                reference = retry;
                out.shifted = true;
            }
        }
    }
    out.references = normal.ends.len();
    out.matched = reference.ends.len();
    out.dates = reference.dates.len();
    out.sparse |= normal.sparse || reference.sparse;
    out.unclassified = include_unknown
        && (current.usage.unclassified > 0 || normal.provisional || reference.provisional);
    out.provisional |= out.unclassified;
    if current.measured() {
        let output = current.usage.output as f64;
        let a = Rate {
            value: output / r.pt(),
            low: output / (r.pt() + r.error()),
            high: output / (r.pt() - r.error()),
        };
        out.measured = Some(a);
        out.overall = normal.index(a);
        if out.hold == Hold::Ready {
            if !reference.enough() && !normal.ends.is_empty() && normal.output == 0 {
                out.hold = Hold::ZeroBaseline;
            } else if out.matched < MIN_SIMILAR {
                out.hold = Hold::FewMatches;
            } else if out.dates < MIN_DATES {
                out.hold = Hold::FewDays;
            } else {
                out.adjusted = reference.index(a);
                if out.adjusted.is_none() {
                    out.hold = Hold::ZeroBaseline;
                }
            }
        }
    }
    (out, reference)
}

// The calculator and its cache belong to one writer connection. A late insert,
// correction or deletion at/before the cached endpoint invalidates it in the
// very transaction that changed the input. No portable identifiers are cached.
#[derive(Default)]
pub(crate) struct Calculator {
    previous: Option<(Id, String, bool, i64)>,
    last_match: Option<(i64, Rate, bool, i64, u32)>,
    timeline: Timeline,
    slices: BTreeMap<(i64, i64), Usage>,
}

const WATCH: &str = "
CREATE TEMP TABLE IF NOT EXISTS watermark(at_ms INTEGER PRIMARY KEY);
CREATE TEMP TRIGGER IF NOT EXISTS late_gap AFTER INSERT ON gaps
BEGIN DELETE FROM watermark WHERE at_ms>=NEW.start_ms; END;
CREATE TEMP TRIGGER IF NOT EXISTS late_exclusion AFTER INSERT ON exclusions
BEGIN DELETE FROM watermark WHERE at_ms>=NEW.start_ms; END;
CREATE TEMP TRIGGER IF NOT EXISTS late_response AFTER INSERT ON usage_events
BEGIN DELETE FROM watermark WHERE at_ms>=NEW.at_ms; END;
CREATE TEMP TRIGGER IF NOT EXISTS correction AFTER UPDATE ON usage_events
BEGIN DELETE FROM watermark WHERE at_ms>=OLD.at_ms; END;
CREATE TEMP TRIGGER IF NOT EXISTS removal AFTER DELETE ON usage_events
BEGIN DELETE FROM watermark WHERE at_ms>=OLD.at_ms; END;
CREATE TEMP TRIGGER IF NOT EXISTS late_quota AFTER INSERT ON quota_observations
BEGIN DELETE FROM watermark WHERE at_ms>=NEW.at_ms; END;
CREATE TEMP TRIGGER IF NOT EXISTS changed_quota AFTER UPDATE ON quota_observations
BEGIN DELETE FROM watermark WHERE at_ms>=OLD.at_ms; END;
CREATE TEMP TRIGGER IF NOT EXISTS removed_quota AFTER DELETE ON quota_observations
BEGIN DELETE FROM watermark WHERE at_ms>=OLD.at_ms; END;";

impl Calculator {
    fn samples(
        &mut self,
        db: &Connection,
        account: Id,
        plan: &str,
        as_of: i64,
        include_unknown: bool,
        days: u32,
    ) -> Result<Vec<Sample>> {
        if self.previous.is_none() {
            db.execute_batch(WATCH)?;
        }
        let valid: bool =
            db.query_row("SELECT EXISTS(SELECT 1 FROM watermark)", [], |r| r.get(0))?;
        let after = self.previous.take().and_then(|(id, contract, mode, at)| {
            (valid && id == account && contract == plan && mode == include_unknown && at <= as_of)
                .then_some(at)
        });
        if after.is_none() {
            self.last_match = None;
            self.timeline = Timeline::default();
            self.slices.clear();
        }
        let ranges = self.timeline.read(db, account, plan, as_of, after, days)?;
        let mut endpoints = BTreeSet::new();
        for r in &ranges {
            endpoints.insert(r.start.at);
            endpoints.insert(r.end.at);
        }
        let mut previous = std::mem::take(&mut self.slices);
        let mut start = None;
        for end in endpoints {
            if let Some(a) = start {
                let key = (a, end);
                let usage = match previous.remove(&key) {
                    Some(u) => u,
                    None => Usage::load(db, account, a, end, include_unknown)?,
                };
                self.slices.insert(key, usage);
            }
            start = Some(end);
        }
        let samples = ranges
            .into_iter()
            .map(|range| {
                let mut usage = Usage::default();
                for (_, bucket) in self.slices.range((range.start.at, 0)..(range.end.at, 0)) {
                    usage.merge(bucket);
                }
                let quality = usage.quality(range);
                Sample {
                    range,
                    usage,
                    quality,
                }
            })
            .collect();
        db.execute("DELETE FROM watermark", [])?;
        db.execute("INSERT INTO watermark VALUES(?1)", [as_of])?;
        self.previous = Some((account, plan.to_string(), include_unknown, as_of));
        Ok(samples)
    }

    pub fn calculate(
        &mut self,
        db: &mut Connection,
        account: Id,
        plan: &str,
        as_of: i64,
        include_unknown: bool,
        days: u32,
    ) -> Result<Snapshot> {
        if account == UNKNOWN_ACCOUNT {
            self.last_match = None;
            return Ok(Snapshot::default());
        }
        let samples = self.samples(db, account, plan, as_of, include_unknown, days)?;
        if !samples
            .first()
            .is_some_and(|s| s.range.current && s.range.end.at == as_of)
        {
            self.last_match = None;
            db.execute("DELETE FROM intervals", [])?;
            return Ok(Snapshot {
                hold: Hold::Gap,
                ..Snapshot::default()
            });
        }
        let (mut out, reference) = compare(&samples, include_unknown, true);
        let tx = db.transaction()?;
        store::invalidate(&tx)?;
        for s in &samples {
            let r = s.range;
            let similar = reference.ends.contains(&r.end.at);
            if !r.regular && !similar {
                continue;
            }
            let reason = if r.current { out.hold } else { s.quality };
            tx.prepare_cached("INSERT INTO intervals(
                end_ms,start_ms,account,plan,reset_ms,pt,start_step,end_step,log_only,current,valid,similar,reason,rule,include_unknown,boundary)
                VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)")?
                .execute(params![r.end.at,r.start.at,account,plan,r.end.reset,r.pt(),r.start.step,r.end.step,
                    s.sparse(),r.current,r.regular && s.measured(),similar,format!("{reason:?}"),RULE,include_unknown,format!("{:?}",r.boundary)])?;
        }
        tx.commit()?;
        let reset = samples[0].range.end.reset;
        self.last_match = self.last_match.filter(|&(end, _, _, old, d)| {
            days == d
                && old.abs_diff(reset) <= 120000
                && samples[0].range.epoch_start <= end
                && end < as_of
                && as_of < old
        });
        if let Some(value) = out.adjusted {
            self.last_match = Some((out.end, value, out.provisional, reset, days));
        } else if matches!(out.hold, Hold::FewMatches | Hold::FewDays) {
            out.last_match = self
                .last_match
                .map(|(end, value, flag, _, _)| (end, value, flag));
        } else {
            self.last_match = None;
        }
        Ok(out)
    }
}

/// A union of known half-open item intervals for local analysis. Missing or
/// reversed endpoints are counted separately and say nothing about sleep.
pub fn elapsed_times(
    items: impl IntoIterator<Item = (Option<i64>, Option<i64>)>,
) -> (u128, u128, usize) {
    let mut spans = Vec::new();
    let mut missing = 0;
    for (a, b) in items {
        match (a, b) {
            (Some(start), Some(end)) if end >= start => spans.push((start, end)),
            _ => missing += 1,
        }
    }
    spans.sort_unstable();
    let (mut union, mut sum, mut right) = (0u128, 0u128, i64::MIN);
    for (a, b) in spans {
        sum += b.abs_diff(a) as u128;
        if b > right {
            union += b.abs_diff(a.max(right)) as u128;
            right = b;
        }
    }
    (union, sum, missing)
}
