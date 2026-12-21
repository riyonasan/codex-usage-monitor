//! Local, platform-independent Codex usage statistics.
mod efficiency;
pub mod ingest;
pub use efficiency::{elapsed_times, Hold, Rate, Snapshot};
pub use intervals::{
    comparison_days, COMPARISON_DAYS, DEFAULT_COMPARISON_DAYS, MIN_A, MIN_DATES, MIN_SIMILAR,
    MIX_LIMIT, TARGET,
};
mod intervals;
mod scan;
mod store;
mod worker;

use std::time::{SystemTime, UNIX_EPOCH};
pub use worker::{Collector, Config, Coverage, Live, Observation, Phase, Progress, Window};

pub fn millis(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

pub fn now() -> i64 {
    millis(SystemTime::now())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    Storage,
    NewerVersion,
    Key,
    Source,
    Cancelled,
    Busy,
}

impl From<rusqlite::Error> for Fault {
    fn from(e: rusqlite::Error) -> Self {
        match e.sqlite_error_code() {
            Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
                Self::Busy
            }
            _ => Self::Storage,
        }
    }
}

type Result<T> = std::result::Result<T, Fault>;
pub const DAY: i64 = 86_400_000;
#[cfg(test)]
mod tests;
