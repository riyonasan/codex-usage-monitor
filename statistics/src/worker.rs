use super::{
    efficiency::Calculator,
    ingest::{self, Quota, UNKNOWN_ACCOUNT},
    now,
    scan::Scan,
    store::{self, Store},
    Fault, Hold, Result, Snapshot, DAY,
};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Clone)]
pub struct Config {
    pub dir: PathBuf,
    pub home: PathBuf,
    pub days: u32,
    pub comparison_days: u32,
    pub app: &'static str,
    pub include_unknown: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct Window {
    pub seconds: Option<u64>,
    pub used: f64,
    pub reset: Option<i64>,
}

impl Window {
    pub fn valid_weekly(self, at: i64) -> bool {
        self.seconds == Some(604800)
            && self.reset.is_some_and(|r| r > at)
            && self.used.is_finite()
            && self.used >= 0.
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Live {
    pub account: Option<[u8; 32]>,
    pub plan: Option<&'static str>,
    pub windows: [Option<Window>; 2],
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Coverage {
    #[default]
    Unknown,
    External,
    Unsynced,
}
#[derive(Debug, Clone, Copy)]
pub struct Observation {
    pub at: i64,
    pub live: Option<Live>,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Starting,
    Scanning,
    Ready,
    Incomplete,
    Retry,
    Stopping,
    Stopped,
    Erasing,
    Erased,
    Failed,
}

#[derive(Clone, Default, Debug)]
pub struct Progress {
    /// Last committed UI input. A queued older result must never replace a
    /// newer account, reset, failure, or coverage declaration.
    pub revision: u64,
    pub comparison_days: u32,
    pub phase: Phase,
    pub fault: Option<Fault>,
    pub done: usize,
    pub total: usize,
    pub failed: usize,
    pub bytes: u64,
    pub missed: u64,
    pub snapshot: Snapshot,
}

#[derive(Clone, Copy, Default)]
struct Loss {
    from: i64,
    to: i64,
    count: u64,
}
impl Loss {
    fn add(&mut self, at: i64) {
        if self.count == 0 {
            self.from = at;
            self.to = at;
        }
        self.from = self.from.min(at);
        self.to = self.to.max(at);
        self.count += 1;
    }
}

struct Shared {
    cancelled: AtomicBool,
    comparison_days: AtomicU32,
    progress: Mutex<Progress>,
    loss: Mutex<Loss>,
    notify: Box<dyn Fn() + Send + Sync>,
}

impl Shared {
    fn publish(&self, p: &Progress) {
        *self.progress.lock().unwrap_or_else(|e| e.into_inner()) = p.clone();
        (self.notify)();
    }
}

#[derive(Clone, Copy)]
enum Input {
    Poll(Option<Live>),
    Declaration { from: i64, mode: Coverage },
}

#[derive(Clone, Copy)]
struct Message {
    revision: u64,
    at: i64,
    input: Input,
}

impl Message {
    fn missed(self, loss: &mut Loss) {
        loss.add(self.at);
        if let Input::Declaration { from, .. } = self.input {
            loss.from = loss.from.min(from);
            loss.to = loss.to.max(from);
        }
    }
}

pub struct Collector {
    shared: Arc<Shared>,
    sender: Option<SyncSender<Message>>,
    // A coalesced wake never occupies a slot in the observation queue.
    wake: SyncSender<()>,
    revision: u64,
    active: Option<(Coverage, i64)>,
}

const CAPACITY: usize = 32;
impl Collector {
    pub fn start(config: Config, notify: impl Fn() + Send + Sync + 'static) -> Result<Self> {
        Self::spawn(config, None, notify)
    }

    pub fn erase(
        config: Config,
        from: i64,
        through: i64,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        Self::spawn(config, Some((from, through)), notify)
    }

    fn spawn(
        config: Config,
        erase: Option<(i64, i64)>,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        let comparison_days = crate::comparison_days(config.comparison_days);
        let shared = Arc::new(Shared {
            cancelled: AtomicBool::new(false),
            comparison_days: AtomicU32::new(comparison_days),
            progress: Mutex::new(Progress {
                phase: if erase.is_some() {
                    Phase::Erasing
                } else {
                    Phase::Starting
                },
                ..Progress::default()
            }),
            loss: Mutex::new(Loss::default()),
            notify: Box::new(notify),
        });
        let (sender, receiver) = mpsc::sync_channel(CAPACITY);
        let (wake, signal) = mpsc::sync_channel(1);
        let worker = Arc::clone(&shared);
        thread::Builder::new()
            .name("usage-statistics".into())
            .spawn(move || {
                if let Some((from, through)) = erase {
                    let result = Store::open(&config.dir, config.app)
                        .and_then(|mut s| s.erase(from, through));
                    worker.publish(&Progress {
                        phase: if result.is_ok() {
                            Phase::Erased
                        } else {
                            Phase::Failed
                        },
                        fault: result.err(),
                        ..Progress::default()
                    });
                    return;
                }
                run(&config, &worker, receiver, signal);
                worker.publish(&Progress {
                    phase: Phase::Stopped,
                    ..Progress::default()
                });
            })
            .map_err(|_| Fault::Storage)?;
        Ok(Self {
            shared,
            sender: erase.is_none().then_some(sender),
            wake,
            revision: 0,
            active: None,
        })
    }

    fn send(&mut self, at: i64, input: Input) {
        if let Some(sender) = &self.sender {
            self.revision = self.revision.wrapping_add(1);
            let m = Message {
                revision: self.revision,
                at,
                input,
            };
            if let Err(TrySendError::Full(_)) = sender.try_send(m) {
                m.missed(&mut self.shared.loss.lock().unwrap_or_else(|e| e.into_inner()));
            }
            let _ = self.wake.try_send(());
        }
    }

    // Coalesce changes, even during an import or a burst of observations.
    pub fn set_comparison_days(&self, days: u32) {
        let days = crate::comparison_days(days);
        if self.shared.comparison_days.swap(days, Ordering::AcqRel) != days {
            let _ = self.wake.try_send(());
        }
    }

    fn mark_through(&mut self, at: i64) {
        if let Some((mode, from)) = self.active {
            self.send(at, Input::Declaration { from, mode });
            self.active = Some((mode, at));
        }
    }

    // Capture both edges, even if the entire declaration occurs between polls.
    // No account is inferred from a previous poll. All overlapping comparisons
    // on this device must respect the user's explicit warning.
    pub fn set_coverage(&mut self, mode: Coverage, at: i64) {
        self.mark_through(at);
        self.active = (mode != Coverage::Unknown).then_some((mode, at));
        self.mark_through(at);
    }

    pub fn submit(&mut self, observation: Observation) {
        self.mark_through(observation.at);
        self.send(observation.at, Input::Poll(observation.live));
    }

    pub fn progress(&self) -> Progress {
        let mut p = self
            .shared
            .progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if p.revision != self.revision
            || p.comparison_days != self.shared.comparison_days.load(Ordering::Acquire)
        {
            p.snapshot = Snapshot::default();
        }
        if self.shared.cancelled.load(Ordering::Acquire) && p.phase != Phase::Stopped {
            p.phase = Phase::Stopping;
        }
        p
    }

    pub fn stop(&mut self) {
        self.set_coverage(Coverage::Unknown, now());
        self.shared.cancelled.store(true, Ordering::Release);
        self.sender.take();
        let _ = self.wake.try_send(());
    }
}

impl Drop for Collector {
    fn drop(&mut self) {
        self.stop();
    }
}

fn record(store: &mut Store, batch: &[Message], loss: Loss) -> Result<()> {
    let tx = store.db.transaction()?;
    if loss.count > 0 && !store::blocked(&store.excluded, loss.from, loss.to) {
        store::gap(
            &tx,
            loss.from,
            loss.to,
            UNKNOWN_ACCOUNT,
            "QueueOrStorage",
            loss.count,
        )?;
    }
    for observation in batch {
        let at = observation.at;
        if store::blocked(&store.excluded, at, at) {
            continue;
        }
        let live = match observation.input {
            Input::Declaration { from, mode } => {
                let reason = match mode {
                    Coverage::External => "External",
                    Coverage::Unsynced => "Unsynced",
                    Coverage::Unknown => continue,
                };
                store::gap(&tx, from.min(at), from.max(at), UNKNOWN_ACCOUNT, reason, 1)?;
                continue;
            }
            Input::Poll(None) => {
                store::gap(&tx, at, at, UNKNOWN_ACCOUNT, "PollFailed", 1)?;
                continue;
            }
            Input::Poll(Some(live)) => live,
        };
        let account = live
            .account
            .map(|a| store.keys.account(&a))
            .unwrap_or_default();
        for window in live.windows.into_iter().flatten() {
            let Some(seconds) = window.seconds.filter(|s| *s > 0 && s % 60 == 0) else {
                store::gap(&tx, at, at, account, "UnknownWindow", 1)?;
                continue;
            };
            let minutes = (seconds / 60) as i64;
            if window.used.is_finite() && window.used >= 0.0 {
                store::quota(
                    &tx,
                    &Quota {
                        account,
                        at,
                        plan: live.plan.and_then(ingest::plan),
                        minutes,
                        used: window.used,
                        reset: window.reset,
                    },
                    "live",
                )?;
            }
        }
    }
    store::invalidate(&tx)?;
    tx.commit()?;
    Ok(())
}

fn refresh(
    store: &mut Store,
    calculator: &mut Calculator,
    last: Option<Observation>,
    config: &Config,
    days: u32,
) -> Result<Snapshot> {
    let Some(Observation {
        at,
        live:
            Some(Live {
                account: Some(digest),
                plan: Some(plan),
                windows: [_, Some(window)],
            }),
        ..
    }) = last
    else {
        *calculator = Calculator::default();
        store.db.execute("DELETE FROM intervals", [])?;
        return Ok(Snapshot::default());
    };
    if !window.valid_weekly(at) {
        *calculator = Calculator::default();
        store.db.execute("DELETE FROM intervals", [])?;
        return Ok(Snapshot {
            hold: Hold::Gap,
            ..Snapshot::default()
        });
    }
    let result = calculator.calculate(
        &mut store.db,
        store.keys.account(&digest),
        plan,
        at,
        config.include_unknown,
        days,
    )?;
    let fresh = result.at(now());
    if fresh.hold == Hold::Stale {
        *calculator = Calculator::default();
        store.db.execute("DELETE FROM intervals", [])?;
    }
    Ok(fresh)
}

// The poller only calls try_send. Never hold a cross-thread lock during
// discovery, decompression, SQLite I/O, retry backoff or callbacks.
fn run(config: &Config, shared: &Shared, receiver: Receiver<Message>, signal: Receiver<()>) {
    let mut progress = Progress::default();
    let mut database = None;
    let mut calculator = Calculator::default();
    let mut scan: Option<Scan> = None;
    let mut next = Instant::now();
    let mut publish = Instant::now();
    let mut batch = Vec::with_capacity(CAPACITY);
    let mut last = None;
    let mut loss = Loss::default();
    loop {
        if scan.is_none()
            && Instant::now() < next
            && batch.is_empty()
            && !shared.cancelled.load(Ordering::Acquire)
        {
            let _ = signal.recv_timeout(next.saturating_duration_since(Instant::now()));
        }
        let stopping = shared.cancelled.load(Ordering::Acquire);
        batch.extend(receiver.try_iter().take(CAPACITY - batch.len()));
        let missed = std::mem::take(&mut *shared.loss.lock().unwrap_or_else(|e| e.into_inner()));
        if missed.count != 0 {
            let n = loss.count + missed.count;
            loss.add(missed.from);
            loss.add(missed.to);
            loss.count = n;
        }
        // Finish at most the already submitted bounded batch on stop. No
        // further discovery, decoding, or collection after the stop request.
        if stopping && batch.is_empty() && loss.count == 0 {
            return;
        }
        let result = (|| -> Result<()> {
            if !stopping && database.is_none() && batch.is_empty() && Instant::now() < next {
                return Ok(());
            }
            if database.is_none() {
                database = Some(Store::open(&config.dir, config.app)?);
            }
            let db = database.as_mut().ok_or(Fault::Storage)?;
            if !batch.is_empty() || loss.count > 0 {
                record(db, &batch, loss)?;
                progress.missed += loss.count;
                loss = Loss::default();
                last = batch.last().and_then(|m| {
                    progress.revision = m.revision;
                    match m.input {
                        Input::Poll(live) => Some(Observation { at: m.at, live }),
                        Input::Declaration { .. } => None,
                    }
                });
                batch.clear();
                next = Instant::now();
            }
            if stopping || shared.cancelled.load(Ordering::Acquire) {
                return Ok(());
            }
            let days = shared.comparison_days.load(Ordering::Acquire);
            // A preference change alone can reuse the last accepted endpoint.
            // Do not restart discovery, shorten retry backoff or create usage.
            if scan.is_none() && Instant::now() < next {
                if progress.phase == Phase::Ready && progress.comparison_days != days {
                    progress.comparison_days = days;
                    progress.snapshot = refresh(db, &mut calculator, last, config, days)?;
                    shared.publish(&progress);
                }
                return Ok(());
            }
            if scan.is_none() {
                let since = if config.days == 0 {
                    0
                } else {
                    now().saturating_sub(i64::from(config.days) * DAY)
                };
                scan = Some(Scan::start(&config.home, db, since)?);
                next = Instant::now() + Duration::from_secs(15 * 60);
                progress.fault = None;
                // A short incremental scan should not flash "Importing" or
                // recreate the hover on every regular poll. Large imports
                // and slow catch-ups still report progress.
                publish = if progress.phase == Phase::Ready {
                    Instant::now() + Duration::from_millis(500)
                } else {
                    Instant::now()
                };
                progress.phase = Phase::Scanning;
                progress.snapshot = Snapshot::default();
            }
            let Some(active) = scan.as_mut() else {
                return Ok(());
            };
            if shared.cancelled.load(Ordering::Acquire) {
                return Ok(());
            }
            let done = active.step(db)?;
            progress.total = active.total;
            progress.done = active.done;
            progress.failed = active.failed;
            progress.bytes = active.bytes;
            if done && next <= Instant::now() {
                // A poll arrived during this scan. Catch up on appends for
                // its endpoint before publishing any interval.
                scan = None;
                return Ok(());
            }
            if done {
                if active.failed > 0 {
                    calculator = Calculator::default();
                    progress.phase = Phase::Incomplete;
                    progress.snapshot = Snapshot::default();
                    db.db.execute("DELETE FROM intervals", [])?;
                } else {
                    progress.phase = Phase::Ready;
                    progress.comparison_days = days;
                    progress.snapshot = refresh(db, &mut calculator, last, config, days)?;
                }
                scan = None;
            }
            if done || publish <= Instant::now() {
                shared.publish(&progress);
                publish = Instant::now() + Duration::from_secs(1);
            }
            Ok(())
        })();
        if stopping {
            return;
        }
        if let Err(fault) = result {
            last = None;
            for sample in batch.drain(..) {
                sample.missed(&mut loss);
            }
            scan = None;
            database = None;
            progress.phase = Phase::Retry;
            progress.fault = Some(fault);
            progress.snapshot = Snapshot::default();
            calculator = Calculator::default();
            shared.publish(&progress);
            next = Instant::now() + Duration::from_secs(30);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_or_expired_weekly_deadline_invalidates_the_display_at_acceptance() {
        let mut w = Window {
            seconds: Some(604800),
            used: 12.,
            reset: Some(20),
        };
        assert!(w.valid_weekly(19));
        assert!(!w.valid_weekly(20));
        w.reset = None;
        assert!(!w.valid_weekly(19));
        w.reset = Some(20);
        w.seconds = Some(18000);
        assert!(!w.valid_weekly(19));
    }

    #[test]
    fn queued_result_cannot_restore_a_previous_account_after_a_failure_or_change() {
        let (sender, receiver) = mpsc::sync_channel(CAPACITY);
        let (wake, signal) = mpsc::sync_channel(1);
        let mut c = Collector {
            shared: Arc::new(Shared {
                cancelled: AtomicBool::new(false),
                comparison_days: AtomicU32::new(crate::DEFAULT_COMPARISON_DAYS),
                progress: Mutex::new(Progress::default()),
                loss: Mutex::new(Loss::default()),
                notify: Box::new(|| {}),
            }),
            sender: Some(sender),
            wake,
            revision: 0,
            active: None,
        };
        let old = Snapshot {
            end: 123,
            measured: Some(crate::Rate {
                value: 20000.,
                ..Default::default()
            }),
            adjusted: Some(crate::Rate {
                value: 90.,
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut result = Progress {
            phase: Phase::Ready,
            snapshot: old,
            comparison_days: crate::DEFAULT_COMPARISON_DAYS,
            ..Default::default()
        };
        c.shared.publish(&result);
        assert!(c.progress().snapshot.adjusted.is_some());
        // A late result for the old period cannot overwrite the new choice.
        c.set_comparison_days(7);
        c.shared.publish(&result);
        assert!(c.progress().snapshot.adjusted.is_none());
        c.set_comparison_days(crate::DEFAULT_COMPARISON_DAYS);
        assert!(c.progress().snapshot.adjusted.is_some());

        // Even a burst of changes leaves the full poll queue available.
        for at in 1..CAPACITY {
            c.submit(Observation {
                at: at as i64,
                live: None,
            });
        }
        for _ in 0..CAPACITY {
            c.set_comparison_days(7);
            c.set_comparison_days(14);
        }
        c.submit(Observation {
            at: CAPACITY as i64,
            live: None,
        });
        assert_eq!(signal.try_iter().count(), 1);
        assert_eq!(receiver.try_iter().count(), CAPACITY);
        assert_eq!(c.shared.loss.lock().unwrap().count, 0);
        result.comparison_days = 14;
        result.revision = c.revision;
        for live in [
            None,
            Some(Live {
                account: Some([2; 32]),
                plan: Some("team"),
                windows: [None, None],
            }),
        ] {
            c.submit(Observation { at: 124, live });
            c.shared.publish(&result);
            assert!(c.progress().snapshot.measured.is_none());
            assert!(c.progress().snapshot.adjusted.is_none());
            result.revision = c.revision;
        }
        c.set_coverage(Coverage::External, 125);
        c.set_coverage(Coverage::Unknown, 126);
        c.shared.publish(&result);
        assert!(c.progress().snapshot.adjusted.is_none());
        result.revision = c.revision;
        c.shared.publish(&result);
        assert!(c.progress().snapshot.adjusted.is_some());
    }
}
