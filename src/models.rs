use std::time::SystemTime;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UsageSection {
    // A genuine zero is a full quota. An absent/invalid window has no gauge.
    pub percentage: Option<f64>,
    pub resets_at: Option<SystemTime>,
}

impl UsageSection {
    pub fn new(used: Option<f64>, resets_at: Option<SystemTime>) -> Self {
        match used.filter(|n| (0.0..=100.0).contains(n)) {
            Some(value) => Self {
                percentage: Some(value),
                resets_at,
            },
            None => Self::default(),
        }
    }

    pub fn remaining(self) -> Option<f64> {
        self.percentage
            .filter(|n| (0.0..=100.0).contains(n))
            .map(|n| 100.0 - n)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PollError {
    AuthRequired,
    NoCredentials,
    TokenExpired,
    NetworkUnavailable,
    RateLimited,
    ServerError,
    RequestFailed,
    NoWindows,
}

#[derive(Clone, Copy, Debug)]
pub struct UsageData {
    pub session: UsageSection,
    pub weekly: UsageSection,
    pub observed_at: SystemTime,
    // Usable quota headers and a retryable request error can coexist.
    pub retry_error: Option<PollError>,
}

impl Default for UsageData {
    fn default() -> Self {
        Self {
            session: UsageSection::default(),
            weekly: UsageSection::default(),
            observed_at: SystemTime::now(),
            retry_error: None,
        }
    }
}

impl UsageData {
    pub fn available(self) -> Option<Self> {
        (self.session.percentage.is_some() || self.weekly.percentage.is_some()).then_some(self)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AppUsageData {
    pub claude_code: Option<UsageData>,
    pub codex: Option<UsageData>,
    pub antigravity: Option<UsageData>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsageWindowKind {
    Session,
    Weekly,
}
