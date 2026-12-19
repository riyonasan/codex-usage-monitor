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

// Only a stable, purpose-specific digest crosses the provider boundary.
// Rotating access tokens must never become identifiers or enter local state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CodexAccount([u8; 32]);

impl CodexAccount {
    pub fn statistics_input(self) -> [u8; 32] {
        self.0
    }

    pub fn from_id(id: Option<&str>) -> Option<Self> {
        use sha2::{Digest, Sha256};
        let id = id?.trim();
        if id.is_empty() {
            return None;
        }
        let mut hash = Sha256::new();
        hash.update(b"codex-usage/account/v1\0");
        hash.update(id.as_bytes());
        Some(Self(hash.finalize().into()))
    }
}

#[derive(Clone, Copy, Debug)]
pub struct UsageData {
    pub codex_account: Option<CodexAccount>,
    pub codex_window_seconds: [Option<u64>; 2],
    pub codex_plan: Option<&'static str>,
    pub session: UsageSection,
    pub weekly: UsageSection,
    pub observed_at: SystemTime,
    // Usable quota headers and a retryable request error can coexist.
    pub retry_error: Option<PollError>,
}

impl Default for UsageData {
    fn default() -> Self {
        Self {
            codex_account: None,
            codex_plan: None,
            codex_window_seconds: [None; 2],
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
