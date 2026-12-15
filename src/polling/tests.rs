use super::*;
use crate::models::UsageSection;
use std::time::UNIX_EPOCH;

fn config() -> Config {
    Config {
        enabled: [false, true, false],
        interval: Duration::from_secs(900),
        allow_model_calls: false,
    }
}

fn clock() -> Clock {
    Clock {
        monotonic: Instant::now(),
        wall: UNIX_EPOCH + Duration::from_secs(2_000_000_000),
    }
}

impl Clock {
    fn after(self, seconds: u64) -> Self {
        let dt = Duration::from_secs(seconds);
        Self {
            wall: self.wall + dt,
            monotonic: self.monotonic + dt,
        }
    }
}

fn sample(at: Clock, reset: SystemTime) -> UsageData {
    UsageData {
        session: UsageSection::new(Some(30.0), Some(reset)),
        weekly: UsageSection::default(),
        observed_at: at.wall,
    }
}

fn complete(
    controller: &mut Controller,
    batch: Batch,
    at: Clock,
    data: &mut AppUsageData,
    reply: Result<UsageData, PollError>,
) -> Changes {
    let cfg = batch.config;
    let done = batch.execute_with(
        |p, allow| {
            assert_eq!(p, Provider::Codex);
            assert!(!allow);
            reply
        },
        |_| vec![],
    );
    let changes = controller.accept(done, cfg, data, at);
    controller.finish();
    changes
}

#[test]
fn single_flight_coalesces_manual_refresh_and_rejects_obsolete_settings_even_after_aba() {
    let (mut c, mut data, now) = (Controller::default(), AppUsageData::default(), clock());
    let cfg = config();
    let first = c.begin(cfg, Trigger::Startup, now).unwrap();
    assert_eq!(c.next_delay(cfg, now), None);
    for _ in 0..10 {
        assert!(c.begin(cfg, Trigger::Manual, now).is_none());
        assert!(c.begin(cfg, Trigger::Timer, now).is_none());
    }
    let other = Config {
        enabled: [true, false, false],
        ..cfg
    };
    assert!(c.begin(other, Trigger::Settings, now).is_none());
    assert!(c.begin(cfg, Trigger::Settings, now).is_none());
    let changes = complete(
        &mut c,
        first,
        now,
        &mut data,
        Ok(sample(now, now.after(100).wall)),
    );
    assert!(!changes.changed && data.codex.is_none() && changes.fresh.codex.is_none());
    assert_eq!(c.next_delay(cfg, now), Some(Duration::ZERO));
    let next = c.begin(cfg, Trigger::Timer, now).unwrap();
    assert!(next.manual);
    complete(
        &mut c,
        next,
        now,
        &mut data,
        Ok(sample(now, now.after(3600).wall)),
    );
    assert!(data.codex.is_some());
    assert!(c.begin(cfg, Trigger::Timer, now).is_none());
    assert_eq!(c.next_delay(cfg, now), Some(cfg.interval));
}

#[test]
fn six_fast_refreshes_per_deadline_survive_rearming_missing_buckets_and_stale_success() {
    let (mut c, mut data, now) = (Controller::default(), AppUsageData::default(), clock());
    let cfg = config();
    let reset = now.after(30).wall;
    let initial = c.begin(cfg, Trigger::Startup, now).unwrap();
    complete(&mut c, initial, now, &mut data, Ok(sample(now, reset)));
    assert_eq!(c.next_delay(cfg, now), Some(Duration::from_secs(35)));
    for i in 1..=6 {
        let at = now.after(30 + i * 5);
        for _ in 0..4 {
            assert_eq!(c.next_delay(cfg, at), Some(Duration::ZERO));
        }
        let batch = c.begin(cfg, Trigger::Timer, at).unwrap();
        assert!(c.begin(cfg, Trigger::Timer, at).is_none());
        complete(&mut c, batch, at, &mut data, Ok(sample(at, reset)));
    }
    let end = now.after(60);
    assert_eq!(c.next_delay(cfg, end), Some(cfg.interval));
    assert!(c.begin(cfg, Trigger::Timer, end.after(5)).is_none());
    let mut missing = sample(end, reset);
    std::mem::swap(&mut missing.weekly, &mut missing.session);
    missing.weekly.resets_at = Some(end.after(5000).wall);
    for result in [missing, sample(end, end.wall), sample(end, reset)] {
        assert!(c.begin(cfg, Trigger::Settings, end).is_none());
        let batch = c.begin(cfg, Trigger::Manual, end).unwrap();
        complete(&mut c, batch, end, &mut data, Ok(result));
        assert_eq!(c.next_delay(cfg, end), Some(cfg.interval));
    }
    let next = c.begin(cfg, Trigger::Manual, end).unwrap();
    complete(
        &mut c,
        next,
        end,
        &mut data,
        Ok(sample(end, end.after(300).wall)),
    );
    assert_eq!(c.next_delay(cfg, end), Some(Duration::from_secs(305)));
}

#[test]
fn backoff_overrides_expired_windows_and_failure_releases_the_slot() {
    for error in [
        PollError::RateLimited,
        PollError::NetworkUnavailable,
        PollError::ServerError,
        PollError::RequestFailed,
    ] {
        let (mut c, mut data, now) = (Controller::default(), AppUsageData::default(), clock());
        let cfg = config();
        let first = c.begin(cfg, Trigger::Startup, now).unwrap();
        complete(&mut c, first, now, &mut data, Ok(sample(now, now.wall)));
        let mut at = now.after(5);
        for seconds in [30, 60, 120, 240, 480, 900, 900] {
            let batch = c.begin(cfg, Trigger::Timer, at).unwrap();
            complete(&mut c, batch, at, &mut data, Err(error));
            assert_eq!(c.next_delay(cfg, at), Some(Duration::from_secs(seconds)));
            for trigger in [Trigger::Manual, Trigger::Settings, Trigger::Timer] {
                assert!(c.begin(cfg, trigger, at.after(5)).is_none());
            }
            at = at.after(seconds);
        }
        let recovered = c.begin(cfg, Trigger::Timer, at).unwrap();
        complete(
            &mut c,
            recovered,
            at,
            &mut data,
            Ok(sample(at, at.after(7200).wall)),
        );
        assert_eq!(c.next_delay(cfg, at), Some(cfg.interval));
        assert_eq!(c.error(Provider::Codex), None);
    }
}

#[test]
fn codex_login_watch_recovers_without_touching_healthy_providers_or_models() {
    let (mut c, mut data, now) = (Controller::default(), AppUsageData::default(), clock());
    let cfg = Config {
        enabled: [true, true, true],
        ..config()
    };
    let before = |mode| {
        assert_eq!(mode, CredentialWatchMode::Codex);
        vec!["before".to_string()]
    };
    let first = c.begin(cfg, Trigger::Startup, now).unwrap().execute_with(
        |p, allow| {
            assert!(!allow);
            if p == Provider::Codex {
                Err(PollError::AuthRequired)
            } else {
                Ok(sample(now, now.after(1800).wall))
            }
        },
        before,
    );
    let changes = c.accept(first, cfg, &mut data, now);
    c.finish();
    assert_eq!(changes.notify, vec![Provider::Codex]);
    assert!(data.claude_code.is_some() && data.antigravity.is_some() && data.codex.is_none());
    assert_eq!(c.next_delay(cfg, now), Some(RETRY));
    let check = now.after(30);
    let unchanged = c.begin(cfg, Trigger::Timer, check).unwrap().execute_with(
        |_, _| panic!("unchanged credentials must not hit any API"),
        before,
    );
    assert!(!c.accept(unchanged, cfg, &mut data, check).changed);
    c.finish();
    let after = now.after(60);
    let changed = c.begin(cfg, Trigger::Timer, after).unwrap().execute_with(
        |p, allow| {
            assert_eq!(p, Provider::Codex);
            assert!(!allow);
            Ok(sample(after, after.after(3600).wall))
        },
        |mode| {
            assert_eq!(mode, CredentialWatchMode::Codex);
            vec!["after".to_string()]
        },
    );
    let fresh = c.accept(changed, cfg, &mut data, after).fresh;
    c.finish();
    assert!(fresh.codex.is_some() && fresh.claude_code.is_none() && fresh.antigravity.is_none());
    assert_eq!(data.claude_code.unwrap().observed_at, now.wall);
    assert_eq!(data.antigravity.unwrap().observed_at, now.wall);
    assert_eq!(c.next_delay(cfg, after), Some(Duration::from_secs(840)));
}

#[test]
fn partial_failures_and_all_provider_errors_keep_independent_retry_schedules() {
    for healthy in [
        Some(Provider::Codex),
        Some(Provider::Claude),
        Some(Provider::Antigravity),
        None,
    ] {
        let (mut c, mut data, now) = (Controller::default(), AppUsageData::default(), clock());
        let cfg = Config {
            enabled: [true, true, true],
            ..config()
        };
        let first = c.begin(cfg, Trigger::Startup, now).unwrap().execute_with(
            |p, _| {
                if Some(p) == healthy {
                    Ok(sample(now, now.after(1800).wall))
                } else if p == Provider::Codex {
                    Err(PollError::RateLimited)
                } else {
                    Err(PollError::NoCredentials)
                }
            },
            |_| vec![],
        );
        let changes = c.accept(first, cfg, &mut data, now);
        c.finish();
        assert!(changes.changed);
        for provider in Provider::ALL {
            assert_eq!(data.slot(provider).is_some(), Some(provider) == healthy);
            assert_eq!(c.error(provider).is_none(), Some(provider) == healthy);
        }
        let next = c.begin(cfg, Trigger::Timer, now.after(30));
        if healthy == Some(Provider::Codex) {
            assert!(next.is_none());
        } else {
            let jobs = next.unwrap().jobs;
            assert_eq!(jobs.len(), 1);
            assert_eq!(jobs[0].provider, Provider::Codex);
        }
    }
}

#[test]
fn suspended_clock_and_deadline_jitter_cannot_create_unbounded_fast_retries() {
    let mut w = Reset::default();
    let at = clock();
    w.observe(Some(at.wall));
    w.attempts = MAX_FAST;
    for offset in [1, 120, 0, 119] {
        w.observe(Some(at.after(offset).wall));
        assert!(w.wait(at.after(86400), Duration::MAX).is_none());
    }
    w.observe(Some(at.after(121).wall));
    assert_eq!(w.wait(at.after(86400), Duration::MAX), Some(Duration::ZERO));
    w.observe(Some(at.wall));
    assert!(w.wait(at.after(86400), Duration::MAX).is_none());
}

#[test]
fn settings_only_fetch_new_or_due_services_and_never_override_backoff() {
    let (mut c, mut data, now) = (Controller::default(), AppUsageData::default(), clock());
    let cfg = config();
    let initial = c.begin(cfg, Trigger::Startup, now).unwrap();
    complete(
        &mut c,
        initial,
        now,
        &mut data,
        Ok(sample(now, now.after(1200).wall)),
    );
    let faster = Config {
        interval: Duration::from_secs(60),
        ..cfg
    };
    assert!(c.begin(faster, Trigger::Settings, now.after(20)).is_none());
    assert_eq!(
        c.next_delay(faster, now.after(20)),
        Some(Duration::from_secs(40))
    );
    let both = Config {
        enabled: [true, true, false],
        ..faster
    };
    let batch = c.begin(both, Trigger::Settings, now.after(20)).unwrap();
    assert!(!c.current(batch.generation.wrapping_sub(1)));
    assert_eq!(batch.jobs.len(), 1);
    let done = batch.execute_with(
        |p, _| {
            assert_eq!(p, Provider::Claude);
            Err(PollError::RateLimited)
        },
        |_| vec![],
    );
    c.accept(done, both, &mut data, now.after(20));
    c.finish();
    assert!(c.begin(faster, Trigger::Settings, now.after(21)).is_none());
    assert!(c.begin(both, Trigger::Settings, now.after(22)).is_none());
    assert_eq!(
        c.next_delay(both, now.after(22)),
        Some(Duration::from_secs(28))
    );
}
