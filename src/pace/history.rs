use super::*;
use crate::models::{CodexAccount, UsageData};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const RESET_DROP: f64 = 5.0;

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub struct History {
    #[serde(skip_serializing_if = "Option::is_none")]
    account: Option<CodexAccount>,
    // Keep the old top-level "samples" array readable in both directions.
    #[serde(flatten)]
    weekly: Series,
    session: Series,
}

// New deadlines already rotate alert keys. Explicit invalidation is
// necessary when the owner or cycle changes without a new deadline.
#[derive(Default, Debug)]
pub struct CycleChanges {
    pub account: bool,
    pub session: bool,
    pub weekly: bool,
}

#[derive(PartialEq, Eq)]
enum SeriesChange {
    Unchanged,
    Recorded,
    EarlyReset,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Series {
    #[serde(deserialize_with = "read_samples")]
    samples: Vec<Sample>,
    level: Level,
    easing_to: Option<Level>,
}

// A legacy row with a null deadline, or a malformed row, must not discard
// the other valid observations in the file.
fn read_samples<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<Sample>, D::Error> {
    Ok(Vec::<serde_json::Value>::deserialize(d)?
        .into_iter()
        .filter_map(|v| serde_json::from_value(v).ok())
        .collect())
}

impl History {
    pub fn load() -> Self {
        history_path()
            .and_then(|p| fs::read(p).ok())
            .and_then(|bytes| Self::decode(&bytes, SystemTime::now()))
            .unwrap_or_default()
    }

    pub(super) fn decode(bytes: &[u8], now: SystemTime) -> Option<Self> {
        let mut history: Self = serde_json::from_slice(bytes).ok()?;
        let now = seconds(now)?;
        history.session.restore(Window::Session, now);
        history.weekly.restore(Window::Weekly, now);
        Some(history)
    }

    // Called once per successful poll, never from the paint or countdown path.
    // Return a byte buffer so the worker can finish the disk I/O outside the UI lock.
    pub fn observe(&mut self, usage: &mut UsageData) -> (Snapshot, Option<Vec<u8>>, CycleChanges) {
        // An earlier deadline is legitimate for a different account. Check
        // ownership before applying the same-account stale response filter.
        let mut cycles = CycleChanges::default();
        let mut account_dirty = false;
        if let Some(account) = usage.codex_account {
            account_dirty = self.account != Some(account);
            cycles.account = match self.account {
                Some(previous) => previous != account,
                None => {
                    // Legacy histories have no owner. Keep compatible rows,
                    // but never let an incompatible future deadline mask a
                    // fresh reading when binding them for the first time.
                    self.session.incompatible(usage.session, usage.observed_at)
                        || self.weekly.incompatible(usage.weekly, usage.observed_at)
                }
            };
            if cycles.account {
                *self = Self::default();
            }
            self.account = Some(account);
        }

        let (session, session_change) =
            self.session
                .observe(Window::Session, usage.session, usage.observed_at);
        let (weekly, weekly_change) =
            self.weekly
                .observe(Window::Weekly, usage.weekly, usage.observed_at);
        cycles.session = cycles.account || session_change == SeriesChange::EarlyReset;
        cycles.weekly = cycles.account || weekly_change == SeriesChange::EarlyReset;
        usage.session = session.section;
        usage.weekly = weekly.section;
        let bytes = if account_dirty
            || session_change != SeriesChange::Unchanged
            || weekly_change != SeriesChange::Unchanged
        {
            serde_json::to_vec(self).ok()
        } else {
            None
        };
        (Snapshot { session, weekly }, bytes, cycles)
    }

    pub fn save(bytes: &[u8]) {
        if let Some(path) = history_path() {
            match replace_file(&path, bytes) {
                Ok(()) => crate::diagnose::log("pace history saved"),
                Err(error) => crate::diagnose::log_error("unable to replace pace history", error),
            }
        }
    }
}

impl Series {
    fn restore(&mut self, window: Window, now: i64) {
        let mut rows = std::mem::take(&mut self.samples);
        rows.sort_by_key(|sample| sample.timestamp);
        for mut sample in rows {
            sample.reset = self.accepted_deadline(sample.reset);
            if sample.timestamp >= 0
                && sample.timestamp <= now
                && (0.0..=100.0).contains(&sample.used)
                && sample.reset > sample.timestamp
                && sample.reset - sample.timestamp <= window.period() + RESET_JITTER as i64
                && time(sample.reset).is_some()
            {
                self.insert(window, sample);
            }
        }
        if self.samples.is_empty() {
            *self = Self::default();
        }
    }

    // Anchor both early and late jitter to the first accepted deadline.
    // A wobbling API timestamp must not hide and then reopen the same quota.
    fn accepted_deadline(&self, reset: i64) -> i64 {
        self.samples
            .last()
            .filter(|s| s.reset.abs_diff(reset) <= RESET_JITTER)
            .map_or(reset, |s| s.reset)
    }

    fn incompatible(&self, section: UsageSection, at: SystemTime) -> bool {
        let (Some(last), Some(now), Some(reset)) = (
            self.samples.last(),
            seconds(at),
            section.resets_at.and_then(seconds),
        ) else {
            return false;
        };
        now > last.timestamp && reset > now && reset < last.reset - RESET_JITTER as i64
    }

    fn observe(
        &mut self,
        window: Window,
        section: UsageSection,
        at: SystemTime,
    ) -> (Assessment, SeriesChange) {
        let Some(used) = section.percentage.filter(|v| (0.0..=100.0).contains(v)) else {
            return (Assessment::default(), SeriesChange::Unchanged);
        };
        let pending = |basis| {
            (
                Assessment {
                    section: if basis == Basis::UnknownReset {
                        UsageSection::new(Some(used), None)
                    } else {
                        section
                    },
                    observed_at: Some(at),
                    basis,
                    ..Assessment::default()
                },
                SeriesChange::Unchanged,
            )
        };
        let Some(timestamp) = seconds(at) else {
            return pending(Basis::ClockReversed);
        };
        let Some(reset) = section.resets_at.and_then(seconds) else {
            return pending(Basis::UnknownReset);
        };
        if let Some(last) = self.samples.last() {
            if timestamp <= last.timestamp
                || (reset < last.reset - RESET_JITTER as i64 && last.reset > timestamp)
            {
                // Late response, duplicate evaluation or clock rollback: keep the
                // accepted timestamp and level, without advancing the release counter.
                let mut previous = assess(window, &self.samples, self.level == Level::Surplus);
                previous.level = self.level;
                previous.easing = self.easing_to.is_some();
                return (previous, SeriesChange::Unchanged);
            }
        }
        let reset = self.accepted_deadline(reset);
        if reset <= timestamp {
            let (mut expired, ..) = pending(Basis::Expired);
            expired.section.resets_at = time(reset);
            return (expired, SeriesChange::Unchanged);
        }
        if reset - timestamp > window.period() + RESET_JITTER as i64 {
            return pending(Basis::UnknownReset);
        }

        let change = self.insert(
            window,
            Sample {
                timestamp,
                used,
                reset,
            },
        );
        let mut result = assess(window, &self.samples, self.level == Level::Surplus);
        self.update_level(result.level);
        result.level = self.level;
        result.easing = self.easing_to.is_some();
        (result, change)
    }

    fn update_level(&mut self, next: Level) {
        if next != Level::Pending && self.level >= Level::Caution && next < self.level {
            if let Some(first) = self.easing_to {
                // Only relax as far as *both* new observations support.
                self.level = first.max(next);
                self.easing_to =
                    (self.level >= Level::Caution && next < self.level).then_some(next);
            } else {
                self.easing_to = Some(next);
            }
        } else {
            self.level = next;
            self.easing_to = None;
        }
    }

    fn insert(&mut self, window: Window, mut sample: Sample) -> SeriesChange {
        let mut change = SeriesChange::Recorded;
        if let Some(last) = self.samples.last().copied() {
            if sample.timestamp <= last.timestamp
                || (sample.reset < last.reset - RESET_JITTER as i64
                    && last.reset > sample.timestamp)
            {
                return SeriesChange::Unchanged;
            }
            sample.reset = self.accepted_deadline(sample.reset);
            if sample.reset != last.reset
                || self
                    .samples
                    .iter()
                    .any(|s| s.used - sample.used >= RESET_DROP)
            {
                if sample.reset == last.reset {
                    change = SeriesChange::EarlyReset;
                }
                *self = Self::default();
            }
        }

        // Keep the newest point even for manual refreshes, plus one sample
        // before the cutoff for interpolation. A 1-minute poll stays useful
        // for 5h without retaining thousands of weekly observations.
        let (spacing, horizon, limit) = match window {
            Window::Session => (MINUTE, HOUR, 128),
            Window::Weekly => (10 * MINUTE, 3 * DAY, 512),
        };
        let n = self.samples.len();
        if n >= 2 && self.samples[n - 1].timestamp - self.samples[n - 2].timestamp < spacing {
            self.samples.pop();
        }
        self.samples.push(sample);
        let before = self
            .samples
            .partition_point(|s| s.timestamp < sample.timestamp - horizon);
        let remove = before
            .saturating_sub(1)
            .max(self.samples.len().saturating_sub(limit));
        self.samples.drain(..remove);
        change
    }
}

fn history_path() -> Option<PathBuf> {
    Some(
        dirs::data_local_dir()?
            .join("CodexUsage")
            .join("pace-history.json"),
    )
}

fn replace_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".pace-{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = OpenOptions::new().create_new(true).write(true).open(&tmp)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        // Same-volume replacement (MoveFileExW with REPLACE_EXISTING on
        // Windows). Never delete or truncate the existing file first.
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    #[test]
    fn warning_relaxes_only_to_a_level_supported_by_two_new_observations() {
        use Level::*;
        let mut series = Series::default();
        for (input, expected) in [
            (Warning, Warning),
            (Normal, Warning),
            (Warning, Warning),
            (Caution, Warning),
            (Normal, Caution),
            (Normal, Normal),
            (Caution, Caution),
            (Warning, Warning),
        ] {
            series.update_level(input);
            assert_eq!(series.level, expected);
        }
    }

    #[test]
    fn corrections_do_not_erase_history_but_early_resets_and_deadline_changes_do() {
        let mut series = Series::default();
        for (i, used) in [48.0, 49.0, 48.0, 50.0].into_iter().enumerate() {
            series.insert(
                Window::Session,
                Sample {
                    timestamp: 1000 + i as i64 * 300,
                    used,
                    reset: if i == 1 { 10_120 } else { 10_000 },
                },
            );
        }
        assert_eq!(series.samples.len(), 4);
        assert_eq!(consumption(&series.samples, 1000, 1900, 1200), Some(2.0));
        series.insert(
            Window::Session,
            Sample {
                timestamp: 2200,
                used: 45.0,
                reset: 10_000,
            },
        );
        assert_eq!(series.samples.len(), 1);
        series.insert(
            Window::Session,
            Sample {
                timestamp: 2500,
                used: 49.0,
                reset: 10_000,
            },
        );
        series.insert(
            Window::Session,
            Sample {
                timestamp: 2800,
                used: 49.0,
                reset: 10_121,
            },
        );
        assert_eq!(series.samples.len(), 1);
        series.insert(
            Window::Session,
            Sample {
                timestamp: 2900,
                used: 80.0,
                reset: 10_000,
            },
        );
        assert_eq!(series.samples.last().unwrap().used, 49.0);
    }

    #[test]
    fn high_frequency_data_stays_bounded_and_keeps_the_interpolation_boundary() {
        for (window, horizon, limit) in
            [(Window::Session, HOUR, 128), (Window::Weekly, 3 * DAY, 512)]
        {
            let mut series = Series::default();
            for timestamp in (0..=horizon + 3600).step_by(5) {
                series.insert(
                    window,
                    Sample {
                        timestamp,
                        used: 20.0,
                        reset: window.period(),
                    },
                );
            }
            assert!(series.samples.len() <= limit);
            assert_eq!(series.samples.last().unwrap().timestamp, horizon + 3600);
            assert!(series.samples[0].timestamp <= 3600);
            assert_eq!(
                consumption(&series.samples, 3600, horizon + 3600, 2 * HOUR),
                Some(0.0)
            );
        }
    }

    #[test]
    fn replace_keeps_old_bytes_on_sharing_violation_and_cleans_temporary_file() {
        let dir = std::env::temp_dir().join(format!(
            "codex-pace-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("pace-history.json");
        replace_file(&path, b"original").unwrap();
        let reader = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&path)
            .unwrap();
        assert!(replace_file(&path, b"partial").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"original");
        drop(reader);
        replace_file(&path, b"replaced").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"replaced");
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
