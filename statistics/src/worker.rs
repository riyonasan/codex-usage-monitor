use super::{
    ingest::{self, Id, Quota, UNKNOWN_ACCOUNT},
    intervals, now,
    scan::Scan,
    store::{self, Store},
    Fault, Result, DAY,
};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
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
    pub app: &'static str,
    pub include_unknown: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct Window {
    pub seconds: Option<u64>,
    pub used: f64,
    pub reset: Option<i64>,
}

#[derive(Debug, Clone, Copy)]
pub struct Live {
    pub account: Option<[u8; 32]>,
    pub plan: Option<&'static str>,
    pub windows: [Option<Window>; 2],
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
    pub phase: Phase,
    pub fault: Option<Fault>,
    pub done: usize,
    pub total: usize,
    pub failed: usize,
    pub bytes: u64,
    pub missed: u64,
    pub current_pt: Option<f64>,
    pub rule: i64,
    pub boundary: Option<intervals::Boundary>,
    pub past: usize,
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
    progress: Mutex<Progress>,
    loss: Mutex<Loss>,
    notify: Box<dyn Fn() + Send + Sync>,
}

impl Shared {
    fn publish(&self, p: &Progress) {
        *self.progress.lock().unwrap_or_else(|e| e.into_inner()) = p.clone();
        (self.notify)();
    }

    fn missed(&self, at: i64) {
        self.loss.lock().unwrap_or_else(|e| e.into_inner()).add(at);
    }
}

pub struct Collector {
    shared: Arc<Shared>,
    sender: Option<SyncSender<Observation>>,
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
        let shared = Arc::new(Shared {
            cancelled: AtomicBool::new(false),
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
                run(&config, &worker, receiver);
                worker.publish(&Progress {
                    phase: Phase::Stopped,
                    ..Progress::default()
                });
            })
            .map_err(|_| Fault::Storage)?;
        Ok(Self {
            shared,
            sender: erase.is_none().then_some(sender),
        })
    }

    pub fn submit(&self, observation: Observation) {
        if let Some(sender) = &self.sender {
            if let Err(TrySendError::Full(_)) = sender.try_send(observation) {
                self.shared.missed(observation.at);
            }
        }
    }

    pub fn progress(&self) -> Progress {
        let mut p = self
            .shared
            .progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if self.shared.cancelled.load(Ordering::Acquire) && p.phase != Phase::Stopped {
            p.phase = Phase::Stopping;
        }
        p
    }

    pub fn stop(&mut self) {
        self.shared.cancelled.store(true, Ordering::Release);
        self.sender.take();
    }
}

impl Drop for Collector {
    fn drop(&mut self) {
        self.stop();
    }
}

fn record(store: &mut Store, batch: &[Observation], loss: Loss) -> Result<()> {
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
        let Some(live) = observation.live else {
            store::gap(&tx, at, at, UNKNOWN_ACCOUNT, "PollFailed", 1)?;
            continue;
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
    last: Option<Observation>,
    progress: &mut Progress,
    _config: &Config,
) -> Result<()> {
    progress.current_pt = None;
    progress.past = 0;
    progress.rule = intervals::RULE;
    progress.boundary = None;
    if let Some(Observation {
        at,
        live:
            Some(Live {
                account: Some(digest),
                plan: Some(plan),
                windows: [_, Some(window)],
            }),
    }) = last
    {
        let account: Id = store.keys.account(&digest);
        if window.seconds == Some(7 * 86400) && window.reset.is_some_and(|r| r > at) {
            let periods = intervals::read(&store.db, account, 10080, plan, at)?;
            if let Some(current) = periods
                .first()
                .filter(|p| p.current && p.end.at == at && !p.gap && p.pt() > p.error())
            {
                progress.boundary = Some(current.boundary);
                progress.current_pt = (current.pt() >= intervals::MIN_A).then_some(current.pt());
                progress.past = periods.iter().filter(|p| !p.current && !p.gap).count();
            }
        }
    }
    Ok(())
}

// The poller only calls try_send. Never hold a cross-thread lock during
// discovery, decompression, SQLite I/O, retry backoff or callbacks.
fn run(config: &Config, shared: &Shared, receiver: Receiver<Observation>) {
    let mut progress = Progress::default();
    let mut database = None;
    let mut scan: Option<Scan> = None;
    let mut next = Instant::now();
    let mut publish = Instant::now();
    let mut batch = Vec::with_capacity(CAPACITY);
    let mut last = None;
    let mut loss = Loss::default();
    while !shared.cancelled.load(Ordering::Acquire) {
        if scan.is_none() && Instant::now() < next && batch.is_empty() {
            match receiver.recv_timeout(next.saturating_duration_since(Instant::now())) {
                Ok(observation) => batch.push(observation),
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
        if shared.cancelled.load(Ordering::Acquire) {
            return;
        }
        batch.extend(receiver.try_iter().take(CAPACITY - batch.len()));
        let missed = std::mem::take(&mut *shared.loss.lock().unwrap_or_else(|e| e.into_inner()));
        if missed.count != 0 {
            let n = loss.count + missed.count;
            loss.add(missed.from);
            loss.add(missed.to);
            loss.count = n;
        }
        let result = (|| -> Result<()> {
            if database.is_none() {
                database = Some(Store::open(&config.dir, config.app)?);
            }
            let db = database.as_mut().ok_or(Fault::Storage)?;
            if !batch.is_empty() || loss.count > 0 {
                record(db, &batch, loss)?;
                progress.missed += loss.count;
                loss = Loss::default();
                if let Some(value) = batch.last() {
                    last = Some(*value);
                }
                batch.clear();
                next = Instant::now();
            }
            if scan.is_none() {
                let since = if config.days == 0 {
                    0
                } else {
                    now().saturating_sub(i64::from(config.days) * DAY)
                };
                scan = Some(Scan::start(&config.home, db, since));
                next = Instant::now() + Duration::from_secs(15 * 60);
                progress.fault = None;
                progress.phase = Phase::Scanning;
                publish = Instant::now();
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
                    progress.phase = Phase::Incomplete;
                    progress.current_pt = None;
                    progress.past = 0;
                    progress.boundary = None;
                    db.db.execute("DELETE FROM intervals", [])?;
                } else {
                    progress.phase = Phase::Ready;
                    refresh(db, last, &mut progress, config)?;
                }
                scan = None;
            }
            if done || publish <= Instant::now() {
                shared.publish(&progress);
                publish = Instant::now() + Duration::from_secs(1);
            }
            Ok(())
        })();
        if let Err(fault) = result {
            for sample in batch.drain(..) {
                loss.add(sample.at);
            }
            scan = None;
            database = None;
            progress.phase = Phase::Retry;
            progress.fault = Some(fault);
            progress.current_pt = None;
            shared.publish(&progress);
            next = Instant::now() + Duration::from_secs(30);
        }
    }
}
