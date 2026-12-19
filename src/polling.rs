//! One asynchronous batch at a time. Each provider has its own deadlines,
//! retry budget and credential watch; unrelated services are never re-polled
//! just because one of them is waiting for a reset or a new login.
use std::time::{Duration, Instant, SystemTime};

use crate::models::{AppUsageData, UsageData};
use crate::pace::{CycleChanges, History, Snapshot, RESET_JITTER};
use crate::poller::{self, CredentialWatchMode, CredentialWatchSnapshot, PollError, Provider};

#[cfg(test)]
mod tests;

const FAST: Duration = Duration::from_secs(5);
const MAX_FAST: u8 = 6;
const RETRY: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
pub struct Clock {
    wall: SystemTime,
    monotonic: Instant,
}

impl Clock {
    pub fn now() -> Self {
        Self {
            wall: SystemTime::now(),
            monotonic: Instant::now(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Config {
    pub enabled: [bool; 3],
    pub interval: Duration,
    pub allow_model_calls: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    Startup,
    Timer,
    Manual,
    Settings,
}

#[derive(Default)]
struct Reset {
    key: Option<SystemTime>,
    visible: Option<SystemTime>,
    attempts: u8,
}

impl Reset {
    fn observe(&mut self, reset: Option<SystemTime>, observed_at: SystemTime) {
        self.visible = reset;
        let Some(deadline) = reset else { return };
        if let Some(previous) = self.key {
            if deadline
                .duration_since(previous)
                .or_else(|_| previous.duration_since(deadline))
                .is_ok_and(|d| d <= Duration::from_secs(RESET_JITTER))
            {
                self.visible = Some(previous);
                return;
            }
            if deadline < previous || deadline <= observed_at {
                // A different but already expired deadline is not evidence of
                // a new cycle. At most use the previous cycle's remaining tries.
                self.visible = (previous <= observed_at).then_some(previous);
                return;
            }
        }
        self.key = Some(deadline);
        self.attempts = 0;
    }

    fn wait(&self, now: Clock, since_poll: Duration) -> Option<Duration> {
        if self.attempts >= MAX_FAST {
            return None;
        }
        let due = self.visible?.checked_add(FAST)?;
        Some(
            due.duration_since(now.wall)
                .unwrap_or_default()
                .max(FAST.saturating_sub(since_poll)),
        )
    }
}

#[derive(Clone)]
struct Watch {
    mode: CredentialWatchMode,
    signature: CredentialWatchSnapshot,
}

#[derive(Default)]
struct Service {
    last: Option<Instant>,
    error: Option<PollError>,
    failures: u32,
    watch: Option<Watch>,
    windows: [Reset; 2],
}

impl Service {
    fn elapsed(&self, now: Clock) -> Duration {
        self.last
            .map(|at| now.monotonic.saturating_duration_since(at))
            .unwrap_or(Duration::MAX)
    }

    fn wait(&self, now: Clock, interval: Duration) -> Duration {
        let elapsed = self.elapsed(now);
        if let Some(watch) = &self.watch {
            // Codex only needs a local file stat. Avoid expensive WSL probes
            // more often than the user's configured interval.
            let delay = if watch.mode == CredentialWatchMode::Codex {
                RETRY.min(interval)
            } else {
                interval
            };
            return delay.saturating_sub(elapsed);
        }
        if self.failures > 0 {
            let backoff = RETRY.saturating_mul(1u32 << (self.failures - 1).min(16));
            return backoff.min(interval).saturating_sub(elapsed);
        }
        let normal = interval.saturating_sub(elapsed);
        self.windows
            .iter()
            .filter_map(|w| w.wait(now, elapsed))
            .fold(normal, Duration::min)
    }

    fn accept(&mut self, result: Reply, now: Clock, manual: bool) -> (Option<UsageData>, bool) {
        self.last = Some(now.monotonic);
        match result {
            Reply::Data(usage) => {
                self.error = usage.retry_error;
                self.watch = None;
                self.failures = if self.error.is_some() {
                    self.failures.saturating_add(1)
                } else {
                    0
                };
                self.windows[0].observe(usage.session.resets_at, usage.observed_at);
                self.windows[1].observe(usage.weekly.resets_at, usage.observed_at);
                (Some(usage), false)
            }
            Reply::Failed(error, watch) => {
                let notify = watch.is_some() && (self.watch.is_none() || manual);
                self.error = Some(error);
                self.watch = watch;
                self.failures = if self.watch.is_some() || error == PollError::NoWindows {
                    0
                } else {
                    self.failures.saturating_add(1)
                };
                for window in &mut self.windows {
                    window.observe(None, now.wall);
                }
                (None, notify)
            }
            Reply::Unchanged => (None, false),
        }
    }
}

#[derive(Default)]
pub struct Controller {
    history: History,
    services: [Service; 3],
    generation: u64,
    running: bool,
    queued: Option<Trigger>,
}

struct Job {
    provider: Provider,
    watch: Option<Watch>,
}

pub struct Batch {
    generation: u64,
    config: Config,
    manual: bool,
    jobs: Vec<Job>,
}

enum Reply {
    Data(UsageData),
    Failed(PollError, Option<Watch>),
    Unchanged,
}

pub struct Completed {
    generation: u64,
    config: Config,
    manual: bool,
    results: Vec<(Provider, Reply)>,
}

#[derive(Default)]
pub struct Changes {
    /// Exact accepted sample before pace history normalizes jitter or thins it.
    pub observation: Option<usage_statistics::Observation>,
    pub fresh: AppUsageData,
    pub snapshot: Option<Snapshot>,
    pub codex_cycles: CycleChanges,
    pub history_bytes: Option<Vec<u8>>,
    pub notify: Vec<Provider>,
    pub changed: bool,
}

impl AppUsageData {
    fn slot(&mut self, provider: Provider) -> &mut Option<UsageData> {
        match provider {
            Provider::Claude => &mut self.claude_code,
            Provider::Codex => &mut self.codex,
            Provider::Antigravity => &mut self.antigravity,
        }
    }
}

impl Controller {
    pub fn with_history(history: History) -> Self {
        Self {
            history,
            ..Self::default()
        }
    }

    pub fn current(&self, generation: u64) -> bool {
        self.generation == generation
    }

    pub fn error(&self, p: Provider) -> Option<PollError> {
        self.services[p as usize].error
    }

    pub fn next_delay(&self, config: Config, now: Clock) -> Option<Duration> {
        if self.running {
            return None;
        }
        if self.queued.is_some() {
            return Some(Duration::ZERO);
        }
        Provider::ALL
            .into_iter()
            .filter(|&p| config.enabled[p as usize])
            .map(|p| self.services[p as usize].wait(now, config.interval))
            .min()
    }

    pub fn begin(&mut self, config: Config, trigger: Trigger, now: Clock) -> Option<Batch> {
        if trigger == Trigger::Settings {
            self.generation = self.generation.wrapping_add(1);
            // Re-enabling a hidden service needs a reading. Preserve backoff
            // and spent reset budgets even if the user toggles it off and on.
            for (service, enabled) in self.services.iter_mut().zip(config.enabled) {
                if !enabled && service.failures == 0 {
                    service.last = None;
                }
            }
        }
        if matches!(trigger, Trigger::Manual | Trigger::Settings)
            && self.queued != Some(Trigger::Manual)
        {
            self.queued = Some(trigger);
        }
        if self.running {
            return None;
        }
        let trigger = self.queued.take().unwrap_or(trigger);
        let mut jobs = Vec::new();
        for provider in Provider::ALL {
            let id = provider as usize;
            if !config.enabled[id] {
                continue;
            }
            let service = &mut self.services[id];
            let wait = service.wait(now, config.interval);
            if !wait.is_zero() && (trigger != Trigger::Manual || service.failures > 0) {
                continue;
            }
            // Charge an actual fast attempt, never a timer setup, a manual
            // request or a tick that arrived while another batch was running.
            let elapsed = service.elapsed(now);
            if trigger != Trigger::Manual && elapsed < config.interval && service.error.is_none() {
                for window in &mut service.windows {
                    if window.wait(now, elapsed) == Some(Duration::ZERO) {
                        window.attempts += 1;
                    }
                }
            }
            jobs.push(Job {
                provider,
                watch: if trigger != Trigger::Manual && service.last.is_some() {
                    service.watch.clone()
                } else {
                    None
                },
            });
        }
        if jobs.is_empty() {
            return None;
        }
        self.running = true;
        Some(Batch {
            generation: self.generation,
            config,
            manual: trigger == Trigger::Manual,
            jobs,
        })
    }

    // Keep the slot until history has been written, so saves cannot overtake
    // one another. A rejected generation has no display or history effects.
    pub fn accept(
        &mut self,
        completed: Completed,
        config: Config,
        data: &mut AppUsageData,
        now: Clock,
    ) -> Changes {
        let mut changes = Changes::default();
        if completed.generation != self.generation || completed.config != config {
            return changes;
        }
        for (provider, mut reply) in completed.results {
            if provider == Provider::Codex {
                use usage_statistics::{millis, Live, Observation, Window};
                changes.observation = match &reply {
                    Reply::Data(u) => Some(Observation {
                        at: millis(u.observed_at),
                        live: Some(Live {
                            account: u.codex_account.map(|id| id.statistics_input()),
                            plan: u.codex_plan,
                            windows: std::array::from_fn(|i| {
                                let w = [u.session, u.weekly][i];
                                w.percentage.map(|used| Window {
                                    seconds: u.codex_window_seconds[i],
                                    used,
                                    reset: w.resets_at.map(millis),
                                })
                            }),
                        }),
                    }),
                    Reply::Failed(..) => Some(Observation {
                        at: millis(now.wall),
                        live: None,
                    }),
                    Reply::Unchanged => None,
                };
            }
            // Normalize Codex deadlines once, after generation validation and
            // before they can reach the retry budget, notifications or UI.
            if let (Provider::Codex, Reply::Data(usage)) = (provider, &mut reply) {
                let (snapshot, bytes, cycles) = self.history.observe(usage);
                if cycles.account {
                    self.services[provider as usize] = Service::default();
                }
                changes.codex_cycles = cycles;
                changes.snapshot = Some(snapshot);
                changes.history_bytes = bytes;
            }
            let service = &mut self.services[provider as usize];
            if matches!(reply, Reply::Unchanged) {
                service.last = Some(now.monotonic);
                continue;
            }
            let (usage, notify) = service.accept(reply, now, completed.manual);
            if let Some(error) = service.error {
                crate::diagnose::log(format!(
                    "{provider:?} usage poll error: {} next_check_ms={}",
                    error.category(),
                    service.wait(now, config.interval).as_millis()
                ));
            }
            *data.slot(provider) = usage;
            *changes.fresh.slot(provider) = usage;
            changes.changed = true;
            if notify {
                changes.notify.push(provider);
            }
        }
        changes
    }

    pub fn finish(&mut self) {
        self.running = false;
    }
}

impl Batch {
    pub fn execute(self, current: impl Fn(u64, Config) -> bool) -> Completed {
        let (generation, config) = (self.generation, self.config);
        self.execute_with(
            |provider, allowed| {
                if !current(generation, config) {
                    return Err(PollError::RequestFailed);
                }
                provider.poll(|| allowed && current(generation, config))
            },
            poller::credential_watch_snapshot,
        )
    }

    fn execute_with(
        self,
        mut poll: impl FnMut(Provider, bool) -> Result<UsageData, PollError>,
        mut snapshot: impl FnMut(CredentialWatchMode) -> CredentialWatchSnapshot,
    ) -> Completed {
        let mut results = Vec::with_capacity(self.jobs.len());
        for job in self.jobs {
            let provider = job.provider;
            // Capture before the network request. A login completed while a
            // failing request was in flight will be noticed on the next tick.
            let before = if let Some(watch) = job.watch {
                let current = snapshot(watch.mode);
                if current == watch.signature {
                    results.push((provider, Reply::Unchanged));
                    continue;
                }
                Some(Watch {
                    mode: watch.mode,
                    signature: current,
                })
            } else if provider == Provider::Codex {
                Some(Watch {
                    mode: CredentialWatchMode::Codex,
                    signature: snapshot(CredentialWatchMode::Codex),
                })
            } else {
                None
            };
            let result = match poll(provider, self.config.allow_model_calls) {
                Ok(usage) => Reply::Data(usage),
                Err(error) => {
                    let watch = provider.watch(error).map(|mode| {
                        before.filter(|w| w.mode == mode).unwrap_or_else(|| Watch {
                            mode,
                            signature: snapshot(mode),
                        })
                    });
                    Reply::Failed(error, watch)
                }
            };
            results.push((provider, result));
        }
        Completed {
            generation: self.generation,
            config: self.config,
            manual: self.manual,
            results,
        }
    }
}
