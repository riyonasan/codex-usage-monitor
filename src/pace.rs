//! Observation-time forecasts. Painting only checks the age of this snapshot.
mod details;
mod history;
#[cfg(test)]
mod tests;

pub use history::{CycleChanges, History};

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::models::{UsageSection, UsageWindowKind as Window};

const MINUTE: i64 = 60;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
pub const RESET_JITTER: u64 = 120;
const EPSILON: f64 = 1e-9;

impl Window {
    pub(crate) fn period(self) -> i64 {
        match self {
            Self::Session => 5 * HOUR,
            Self::Weekly => 7 * DAY,
        }
    }

    fn unit(self) -> i64 {
        match self {
            Self::Session => HOUR,
            Self::Weekly => DAY,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Level {
    #[default]
    Pending,
    Surplus,
    Normal,
    Caution,
    Warning,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Basis {
    #[default]
    Missing,
    UnknownReset,
    Expired,
    Stale,
    ClockReversed,
    Provisional,
    QuarterHour,
    Hour,
    Blended,
    Variable,
    FirstDay,
    Daily,
    Gap,
    Exhausted,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Outcome {
    RunsOut(SystemTime),
    Left(f64),
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Assessment {
    pub section: UsageSection,
    pub observed_at: Option<SystemTime>,
    pub level: Level,
    pub basis: Basis,
    pub budget: Option<f64>,
    pub forecast: Option<f64>,
    pub outcome: Option<Outcome>,
    pub easing: bool,
    // An observed average (including idle time) is never a substitute for a forecast.
    pub average: Option<(f64, Duration)>,
}

impl Assessment {
    fn pending(self, basis: Basis) -> Self {
        Self {
            section: self.section,
            observed_at: self.observed_at,
            basis,
            ..Self::default()
        }
    }

    fn at(self, now: SystemTime, max_age: Duration) -> Self {
        let Some(at) = self.observed_at else {
            return self;
        };
        if self.section.resets_at.is_some_and(|reset| reset <= now) {
            Self {
                section: UsageSection::default(),
                ..self.pending(Basis::Expired)
            }
        } else if now < at {
            self.pending(Basis::ClockReversed)
        } else if now.duration_since(at).is_ok_and(|age| age >= max_age) {
            self.pending(Basis::Stale)
        } else {
            self
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Snapshot {
    pub session: Assessment,
    pub weekly: Assessment,
}

impl Snapshot {
    pub fn at(self, now: SystemTime, interval_ms: u32) -> Self {
        let max_age = max_age(interval_ms);
        Self {
            session: self.session.at(now, max_age),
            weekly: self.weekly.at(now, max_age),
        }
    }

    pub fn until_stale(self, now: SystemTime, interval_ms: u32) -> Option<Duration> {
        [self.session, self.weekly]
            .into_iter()
            .filter_map(|a| {
                a.observed_at?
                    .checked_add(max_age(interval_ms))?
                    .duration_since(now)
                    .ok()
            })
            .min()
    }
}

fn max_age(interval_ms: u32) -> Duration {
    Duration::from_millis(2 * interval_ms as u64).max(Duration::from_secs(30 * 60))
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
struct Sample {
    timestamp: i64,
    used: f64,
    reset: i64,
}

fn seconds(time: SystemTime) -> Option<i64> {
    time.duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs()
        .try_into()
        .ok()
}

fn time(seconds: i64) -> Option<SystemTime> {
    UNIX_EPOCH.checked_add(Duration::from_secs(seconds.try_into().ok()?))
}

fn interpolate(a: Sample, b: Sample, at: i64) -> f64 {
    a.used + (b.used - a.used) * ((at - a.timestamp) as f64 / (b.timestamp - a.timestamp) as f64)
}

// Short-term rates need continuous coverage. A single long gap can hide a burst.
fn consumption(samples: &[Sample], start: i64, end: i64, max_gap: i64) -> Option<f64> {
    let first = samples
        .partition_point(|s| s.timestamp <= start)
        .checked_sub(1)?;
    let last = samples.partition_point(|s| s.timestamp < end);
    let span = samples.get(first..=last)?;
    if span.len() < 2
        || span
            .windows(2)
            .any(|w| w[1].timestamp - w[0].timestamp > max_gap)
    {
        return None;
    }
    let n = span.len();
    let used = interpolate(span[n - 2], span[n - 1], end) - interpolate(span[0], span[1], start);
    Some(used.max(0.0))
}

struct Estimate {
    forecast: Option<f64>,
    // Keep a 15-point cushion at the faster recent rate. A return to
    // an earlier, non-overlapping pace must at least last until reset.
    check_rate: Option<f64>,
    earlier_peak: Option<f64>,
    basis: Basis,
}

fn session_rate(samples: &[Sample], now: i64) -> Estimate {
    let short = consumption(samples, now - 15 * MINUTE, now, 20 * MINUTE).map(|n| n * 4.0);
    let long = consumption(samples, now - HOUR, now, 65 * MINUTE);
    let (forecast, basis) = match (short, long) {
        (Some(q), Some(h)) => (Some(0.6 * q + 0.4 * h), Basis::Blended),
        (Some(q), None) => (Some(q), Basis::QuarterHour),
        (None, Some(h)) => (Some(h), Basis::Hour),
        (None, None) => (None, Basis::Provisional),
    };
    Estimate {
        forecast,
        basis,
        check_rate: long.map(|h| short.map_or(h, |q| q.max(h))),
        earlier_peak: short.zip(long).and_then(|_| {
            consumption(samples, now - HOUR, now - 15 * MINUTE, 65 * MINUTE).map(|used| used / 0.75)
        }),
    }
}

// Series already separates reset cycles. Cumulative counters at the two
// day boundaries include any consumption while this PC was asleep. Only
// interpolation *across* a boundary needs a gap limit.
fn weekly_boundary(samples: &[Sample], at: i64) -> Option<f64> {
    let index = samples.partition_point(|s| s.timestamp < at);
    let right = *samples.get(index)?;
    if right.timestamp == at {
        return Some(right.used);
    }
    let left = samples[index.checked_sub(1)?];
    (right.timestamp - left.timestamp <= 2 * HOUR).then(|| interpolate(left, right, at))
}

fn daily_consumption(samples: &[Sample], end: i64) -> Option<f64> {
    let start_used = weekly_boundary(samples, end - DAY)?;
    Some((weekly_boundary(samples, end)? - start_used).max(0.0))
}

fn weekly_rate(samples: &[Sample], now: i64) -> Estimate {
    // Don't project an older day's rate into an unobserved recent day.
    let Some(latest) = daily_consumption(samples, now) else {
        let basis = if now - samples[0].timestamp < DAY {
            Basis::FirstDay
        } else {
            Basis::Gap
        };
        return Estimate {
            forecast: None,
            check_rate: None,
            earlier_peak: None,
            basis,
        };
    };
    let mut sum = latest * 0.5;
    let mut weights = 0.5;
    let mut earlier_peak: Option<f64> = None;
    for (end, weight) in [(now - DAY, 0.3), (now - 2 * DAY, 0.2)] {
        if let Some(used) = daily_consumption(samples, end) {
            sum += used * weight;
            weights += weight;
            earlier_peak = Some(earlier_peak.map_or(used, |peak| peak.max(used)));
        }
    }
    Estimate {
        forecast: Some(sum / weights),
        basis: Basis::Daily,
        check_rate: Some(latest),
        earlier_peak,
    }
}

fn provisional(remaining: f64, seconds: i64) -> Level {
    let ratio = remaining * (5 * HOUR) as f64 / (100.0 * seconds as f64);
    if ratio < 0.75 {
        Level::Warning
    } else if ratio < 1.0 {
        Level::Caution
    } else {
        Level::Normal
    }
}

fn classify(
    window: Window,
    rate: f64,
    budget: f64,
    surplus: f64,
    blue_allowed: bool,
    was_blue: bool,
) -> Level {
    let limit = match window {
        Window::Session => 1.30,
        Window::Weekly => 1.25,
    };
    if rate > budget * limit + EPSILON {
        Level::Warning
    } else if rate > budget + EPSILON {
        Level::Caution
    } else if blue_allowed && surplus + EPSILON >= if was_blue { 15.0 } else { 20.0 } {
        Level::Surplus
    } else {
        Level::Normal
    }
}

fn assess(window: Window, samples: &[Sample], was_blue: bool) -> Assessment {
    let current = *samples.last().expect("just recorded a valid observation");
    let remaining = 100.0 - current.used;
    let seconds_left = current.reset - current.timestamp;
    let units = seconds_left as f64 / window.unit() as f64;
    let budget = remaining / units;
    let mut result = Assessment {
        section: UsageSection::new(Some(current.used), time(current.reset)),
        observed_at: time(current.timestamp),
        budget: Some(budget),
        ..Assessment::default()
    };
    if remaining == 0.0 {
        result.level = Level::Warning;
        result.basis = Basis::Exhausted;
        result.outcome = result.observed_at.map(Outcome::RunsOut);
        return result;
    }
    let Estimate {
        forecast: rate,
        basis,
        check_rate,
        earlier_peak,
    } = match window {
        Window::Session => session_rate(samples, current.timestamp),
        Window::Weekly => weekly_rate(samples, current.timestamp),
    };
    result.basis = basis;
    result.forecast = rate;
    if let Some(rate) = rate {
        let surplus = remaining - rate * units;
        result.level = classify(
            window,
            rate,
            budget,
            surplus,
            check_rate.is_some(),
            was_blue,
        );
        if result.level == Level::Surplus
            && (check_rate.is_some_and(|v| remaining - v * units + EPSILON < 15.0)
                || earlier_peak.is_some_and(|v| v > budget + EPSILON))
        {
            result.level = Level::Normal;
            result.basis = Basis::Variable;
        }
        result.outcome = if surplus < -EPSILON && rate > 0.0 {
            let offset = (remaining / rate * window.unit() as f64).round() as i64;
            time(current.timestamp + offset).map(Outcome::RunsOut)
        } else {
            Some(Outcome::Left(surplus.max(0.0)))
        };
    } else if basis == Basis::Provisional {
        result.level = provisional(remaining, seconds_left);
    } else if matches!(basis, Basis::Gap | Basis::FirstDay) {
        let first = samples[0];
        let elapsed = current.timestamp - first.timestamp;
        if elapsed >= HOUR {
            let average = (current.used - first.used).max(0.0) * DAY as f64 / elapsed as f64;
            result.average = Some((average, Duration::from_secs(elapsed as u64)));
        }
    }
    result
}
