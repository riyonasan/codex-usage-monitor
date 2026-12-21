//! All automatic tests use synthetic rollouts in fresh local directories.
use super::{scan::Scan, store::Store, *};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};
use tempfile::{tempdir, TempDir};

fn db(dir: &Path) -> Store {
    Store::open(dir, "test").unwrap()
}
fn count(s: &Store, sql: &str) -> i64 {
    s.db.query_row(sql, [], |r| r.get(0)).unwrap()
}
fn scan(s: &mut Store, root: &Path) -> Scan {
    let mut scan = Scan::start(root, s, 0).unwrap();
    while !scan.step(s).unwrap() {}
    scan
}
fn row(second: u8, kind: &str, payload: Value) -> String {
    format!(
        "{}\n",
        json!({"timestamp":format!("2026-01-01T00:00:{second:02}Z"),"type":kind,"payload":payload})
    )
}
fn header() -> String {
    row(
        0,
        "session_meta",
        json!({"id":"threadPRIVATE","creator_user_id":"PRIVATE","creator_account_id":"accountPRIVATE",
        "account_scoped":true,"thread_source":"user","cwd":"PRIVATE","instructions":"PRIVATE","auth":{"secret":"PRIVATE"}}),
    ) + &row(
        1,
        "turn_context",
        json!({"turn_id":"turnPRIVATE","effort":"high","service_tier":"priority","model":"gpt-5.1","auth_mode":"chatgpt"}),
    )
}
fn response(n: u8, output: i64) -> String {
    row(
        n,
        "token_usage_record",
        json!({"response_id":format!("PRIVATE{n}"),"turn_id":"turnPRIVATE","usage":{
        "input_tokens":100,"cached_input_tokens":90,"output_tokens":output,"reasoning_output_tokens":5,"total_tokens":100+output}}),
    )
}
fn sample() -> String {
    header()
        + &row(
            2,
            "event_msg",
            json!({"type":"item_completed","turn_id":"turnPRIVATE","item":{"type":"McpToolCall","id":"PRIVATE","arguments":"PRIVATE","result":"PRIVATE"},
            "started_at_ms":1767225601000_i64,"completed_at_ms":1767225602000_i64}),
        )
        + &response(3, 20)
        + &row(
            4,
            "event_msg",
            json!({"type":"task_complete","turn_id":"turnPRIVATE","last_agent_message":"PRIVATE","duration_ms":3120,"time_to_first_token_ms":210}),
        )
        + &row(
            5,
            "event_msg",
            json!({"type":"token_count","rate_limits":{"limit_id":"codex","plan_type":"plus","primary":{"window_minutes":10080,"used_percent":4,"resets_at":1767801600}}}),
        )
}
fn fixture() -> (TempDir, PathBuf) {
    let d = tempdir().unwrap();
    let path = d.path().join("sessions").join("PRIVATE.jsonl");
    fs::create_dir(path.parent().unwrap()).unwrap();
    (d, path)
}

#[test]
fn t6_partial_append_restart_and_transaction_crash() {
    if let Some(work) = std::env::var_os("STATS_CRASH_TEST") {
        let root = Path::new(&work);
        scan(&mut db(root), root);
        panic!("failed to hit test commit point");
    }
    let (d, path) = fixture();
    let tail = response(6, 30);
    let prefix = sample();
    fs::write(&path, prefix.clone() + &tail[..15]).unwrap();
    let mut s = db(d.path());
    assert_eq!(scan(&mut s, d.path()).total, 1);
    assert_eq!(
        count(&s, "SELECT offset FROM ingestion_state"),
        prefix.len() as i64
    );
    assert_eq!(count(&s, "SELECT sum(output) FROM usage_events"), 20);
    drop(s);
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(&tail.as_bytes()[15..])
        .unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "tests::t6_partial_append_restart_and_transaction_crash",
        ])
        .env("STATS_CRASH_TEST", d.path())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(91));
    let mut s = db(d.path());
    assert_eq!(
        count(&s, "SELECT offset FROM ingestion_state"),
        prefix.len() as i64
    );
    assert_eq!(count(&s, "SELECT sum(output) FROM usage_events"), 20);
    assert_eq!(scan(&mut s, d.path()).bytes, tail.len() as u64);
    assert_eq!(count(&s, "SELECT sum(output) FROM usage_events"), 50);
    assert_eq!(scan(&mut s, d.path()).bytes, 0);
}

#[test]
fn scan_signature_respects_a_longer_backfill_and_a_new_format() {
    let (dir, path) = fixture();
    fs::write(&path, sample()).unwrap();
    let mut s = db(dir.path());
    let mut limited = Scan::start(dir.path(), &s, 1767225604000).unwrap();
    while !limited.step(&mut s).unwrap() {}
    assert_eq!(count(&s, "SELECT count(*) FROM usage_events"), 0);
    assert_eq!(Scan::start(dir.path(), &s, 1767225605000).unwrap().total, 0);
    assert_eq!(scan(&mut s, dir.path()).total, 1);
    assert_eq!(count(&s, "SELECT count(*) FROM usage_events"), 1);
    assert_eq!(scan(&mut s, dir.path()).bytes, 0);
    s.db.execute("UPDATE ingestion_state SET format=0", [])
        .unwrap();
    assert_eq!(scan(&mut s, dir.path()).total, 1);
    assert_eq!(count(&s, "SELECT count(*) FROM usage_events"), 1);
}

#[test]
fn archive_compress_truncate_replace_and_conflicts_are_idempotent() {
    let (d, path) = fixture();
    let mut s = db(d.path());
    fs::write(&path, sample()).unwrap();
    scan(&mut s, d.path());
    let archive = d.path().join("archived_sessions");
    fs::create_dir(&archive).unwrap();
    fs::write(
        archive.join("other.jsonl.zst"),
        zstd::stream::encode_all(sample().as_bytes(), 1).unwrap(),
    )
    .unwrap();
    fs::write(&path, header() + &response(6, 30)).unwrap();
    scan(&mut s, d.path());
    assert_eq!(count(&s, "SELECT sum(output) FROM usage_events"), 50);
    assert_eq!(count(&s, "SELECT max(generation) FROM ingestion_state"), 2);
    fs::write(&path, header() + &response(7, 40) + &response(3, 25)).unwrap();
    scan(&mut s, d.path());
    assert_eq!(
        count(
            &s,
            "SELECT sum(output) FROM usage_events WHERE NOT conflict"
        ),
        70
    );
    assert_eq!(
        count(&s, "SELECT count(*) FROM gaps WHERE reason='Conflict'"),
        1
    );
    assert_eq!(count(&s, "SELECT count(*) FROM timings"), 2);
    assert_eq!(count(&s, "SELECT count(*) FROM quota_observations"), 1);
    assert_eq!(scan(&mut s, d.path()).total, 0);
}

#[test]
fn v1_upgrade_preserves_raw_measurements_and_rolls_back_on_failure() {
    let d = tempdir().unwrap();
    let sample_id = [1u8; 16];
    let device = db(d.path()).keys.id("device", b"local");
    let path = d.path().join("stats.sqlite3");
    // Use a separate file to construct exactly the previous commit's schema.
    let old = d.path().join("old.db");
    let v1 = Connection::open(&old).unwrap();
    v1.execute_batch(include_str!("schema.sql")).unwrap();
    v1.execute("INSERT INTO metadata VALUES(1,?1,'test','test')", [device])
        .unwrap();
    v1.execute(
        "INSERT INTO quota_observations VALUES(?1,10080,10,'log','pro_lite',5,100,1,0)",
        [sample_id],
    )
    .unwrap();
    v1.execute_batch("CREATE TABLE quota_context(val INTEGER);")
        .unwrap();
    drop(v1);
    fs::copy(old, &path).unwrap();
    assert!(Store::open(d.path(), "test").is_err());
    let old = Connection::open(path).unwrap();
    assert_eq!(
        old.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    old.execute_batch("DROP TABLE quota_context").unwrap();
    drop(old);
    let updated = db(d.path());
    assert_eq!(count(&updated, "PRAGMA user_version"), 2);
    assert_eq!(
        count(
            &updated,
            "SELECT used=5 FROM quota_observations WHERE plan='prolite'"
        ),
        1
    );
    assert_eq!(
        count(
            &updated,
            "SELECT count(*) FROM intervals WHERE boundary IS NOT NULL"
        ),
        0
    );
}

#[test]
fn t8_corruption_does_not_stop_other_files_or_replace_newer_schema() {
    let (d, path) = fixture();
    fs::write(&path, sample()).unwrap();
    let compressed = path.with_extension("jsonl.zst");
    fs::write(&compressed, b"PRIVATE broken compressed log").unwrap();
    let mut s = db(d.path());
    assert_eq!(scan(&mut s, d.path()).failed, 1);
    assert_eq!(count(&s, "SELECT count(*) FROM usage_events"), 1);
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM ingestion_state WHERE status='failed'"
        ),
        1
    );
    fs::write(
        compressed,
        zstd::stream::encode_all(sample().as_bytes(), 1).unwrap(),
    )
    .unwrap();
    assert_eq!(scan(&mut s, d.path()).failed, 0);
    s.db.pragma_update(None, "user_version", 200).unwrap();
    drop(s);
    assert!(matches!(
        Store::open(d.path(), "test"),
        Err(Fault::NewerVersion)
    ));
    let readonly = Connection::open_with_flags(
        d.path().join("stats.sqlite3"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    assert_eq!(
        readonly
            .query_row("SELECT count(*) FROM usage_events", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn t9_no_private_text_in_database_wal_checkpoint_or_key() {
    let (d, path) = fixture();
    fs::write(&path, sample()).unwrap();
    let mut s = db(d.path());
    scan(&mut s, d.path());
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM usage_events WHERE auth='ChatGpt' AND charge='Included'"
        ),
        1
    );
    assert_eq!(
        count(&s, "SELECT count(*) FROM timings WHERE kind='mcp'"),
        1
    );
    for file in fs::read_dir(d.path())
        .unwrap()
        .flatten()
        .filter(|f| f.path().is_file())
    {
        if file.file_name() == "stats.writer" {
            // Windows excludes read handles while the writer lock is held.
            assert_eq!(file.metadata().unwrap().len(), 0);
            continue;
        }
        assert!(!fs::read(file.path())
            .unwrap()
            .windows(7)
            .any(|w| w == b"PRIVATE"));
    }
}

#[test]
fn t12_period_and_all_deletes_survive_restarts_and_compressed_rescans() {
    let (d, path) = fixture();
    let log = sample() + &response(6, 40);
    fs::write(&path, &log).unwrap();
    let mut s = db(d.path());
    scan(&mut s, d.path());
    s.erase(1767225603000, 1767225603000).unwrap();
    drop(s);
    let mut s = db(d.path());
    fs::write(
        path.with_extension("jsonl.zst"),
        zstd::stream::encode_all(log.as_bytes(), 1).unwrap(),
    )
    .unwrap();
    scan(&mut s, d.path());
    assert_eq!(count(&s, "SELECT sum(output) FROM usage_events"), 40);
    s.erase(0, 1767225610000).unwrap();
    drop(s);
    let mut s = db(d.path());
    scan(&mut s, d.path());
    for table in [
        "sessions",
        "contexts",
        "usage_events",
        "timings",
        "quota_observations",
        "intervals",
    ] {
        assert_eq!(count(&s, &format!("SELECT count(*) FROM {table}")), 0);
    }
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM ingestion_state WHERE checkpoint IS NOT NULL"
        ),
        0
    );
    assert_eq!(fs::read_to_string(path).unwrap(), log);
}

fn config(d: &Path) -> Config {
    Config {
        dir: d.into(),
        home: d.into(),
        days: 0,
        comparison_days: DEFAULT_COMPARISON_DAYS,
        app: "test",
        include_unknown: true,
    }
}
fn wait_for(c: &Collector, condition: impl Fn(&Progress) -> bool) {
    let start = Instant::now();
    while !condition(&c.progress()) {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{:?}",
            c.progress()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}
fn observation(n: i64) -> Observation {
    Observation {
        at: 1767225600000 + n,
        live: Some(Live {
            plan: Some("plus"),
            account: Some([1; 32]),
            windows: [
                None,
                Some(Window {
                    seconds: Some(604800),
                    used: 45.,
                    reset: Some(1767801600000),
                }),
            ],
        }),
    }
}

#[test]
fn live_period_switch_reuses_latest_observation_without_import_or_poll() {
    let (dir, path) = fixture();
    let mut cfg = config(dir.path());
    cfg.days = 35;
    cfg.comparison_days = 7;
    let mut c = Collector::start(cfg, || {}).unwrap();
    let end = now();
    for (age, used) in [(1, 10.), (0, 20.)] {
        c.submit(Observation {
            at: end - age * DAY,
            live: Some(Live {
                plan: Some("plus"),
                account: Some([1; 32]),
                windows: [
                    None,
                    Some(Window {
                        seconds: Some(604800),
                        used,
                        reset: Some(end + DAY),
                    }),
                ],
            }),
        });
    }
    wait_for(&c, |p| p.phase == Phase::Ready && p.snapshot.end == end);
    assert_eq!(c.progress().comparison_days, 7);
    // An added log should wait for a real poll or the scheduled scan.
    fs::write(&path, sample()).unwrap();
    for days in [14, 28, 7] {
        c.set_comparison_days(days);
        wait_for(&c, |p| p.comparison_days == days && p.snapshot.end == end);
        let p = c.progress();
        assert_eq!((p.snapshot.pt, p.revision, p.missed), (10., 2, 0));
    }
    c.stop();
    wait_for(&c, |p| p.phase == Phase::Stopped);
    let s = db(dir.path());
    assert_eq!(count(&s, "SELECT count(*) FROM ingestion_state"), 0);
    assert_eq!(count(&s, "SELECT count(*) FROM quota_observations"), 2);
    assert_eq!(count(&s, "SELECT count(*) FROM gaps"), 0);
}

#[test]
fn a_short_only_poll_breaks_live_confirmation_but_does_not_invalidate_the_interval() {
    for partial in [true, false] {
        let dir = tempdir().unwrap();
        let end = now();
        let reset = end + DAY;
        let log = end - 45_000;
        {
            let mut s = db(dir.path());
            let tx = s.db.transaction().unwrap();
            store::quota(
                &tx,
                &ingest::Quota {
                    account: s.keys.account(&[1; 32]),
                    at: log,
                    plan: Some("plus"),
                    minutes: 10080,
                    used: 29.,
                    reset: Some(reset),
                },
                "log",
            )
            .unwrap();
            tx.commit().unwrap();
        }
        let mut c = Collector::start(config(dir.path()), || {}).unwrap();
        for (at, used) in [
            (end - DAY, 30.),
            (end - 90_000, 32.),
            (end - 60_000, 32.),
            (end - 10_000, 32.),
            (end, 40.),
        ] {
            let session = Some(Window {
                seconds: Some(18000),
                used: 50.,
                reset: Some(at + 60000),
            });
            let weekly = if partial && at == end - 60_000 {
                None
            } else {
                Some(Window {
                    seconds: Some(604800),
                    used,
                    reset: Some(reset),
                })
            };
            c.submit(Observation {
                at,
                live: Some(Live {
                    account: Some([1; 32]),
                    plan: Some("plus"),
                    windows: [session, weekly],
                }),
            });
        }
        wait_for(&c, |p| p.phase == Phase::Ready && p.snapshot.end == end);
        let result = c.progress().snapshot;
        let expected = if partial {
            (log, 11.)
        } else {
            (end - DAY, 10.)
        };
        assert_eq!((result.start, result.pt), expected);
        assert_eq!(result.hold, Hold::Unobserved);
        c.stop();
        wait_for(&c, |p| p.phase == Phase::Stopped);
    }
}

#[test]
fn short_coverage_declarations_between_polls_are_recorded_and_survive_stop() {
    let d = tempdir().unwrap();
    let mut c = Collector::start(config(d.path()), || {}).unwrap();
    wait_for(&c, |p| p.phase == Phase::Ready);
    c.submit(observation(0));
    c.set_coverage(Coverage::External, 1767225600100);
    c.set_coverage(Coverage::Unsynced, 1767225600200);
    c.set_coverage(Coverage::Unknown, 1767225600300);
    assert!(c.progress().snapshot.adjusted.is_none());
    c.submit(observation(500));
    c.stop();
    wait_for(&c, |p| p.phase == Phase::Stopped);
    let s = db(d.path());
    assert_eq!(count(&s,"SELECT count(*) FROM gaps WHERE reason='External' AND start_ms=1767225600100 AND end_ms=1767225600200"),1);
    assert_eq!(count(&s,"SELECT count(*) FROM gaps WHERE reason='Unsynced' AND start_ms=1767225600200 AND end_ms=1767225600300"),1);
    assert_eq!(
        count(&s, "SELECT count(*) FROM gaps WHERE reason='PollFailed'"),
        0
    );
    assert_eq!(count(&s, "SELECT count(*) FROM quota_observations"), 2);
}

#[test]
fn t8_locked_database_and_saturation_leave_submission_nonblocking() {
    let (d, path) = fixture();
    fs::write(&path, sample()).unwrap();
    drop(db(d.path()));
    let other = Connection::open(d.path().join("stats.sqlite3")).unwrap();
    other.execute_batch("BEGIN IMMEDIATE;").unwrap();
    let mut c = Collector::start(config(d.path()), || {}).unwrap();
    let start = Instant::now();
    for i in 0..5000 {
        c.submit(observation(i));
    }
    assert!(start.elapsed() < Duration::from_secs(1));
    wait_for(&c, |p| p.phase == Phase::Retry);
    other.execute_batch("ROLLBACK;").unwrap();
    c.submit(observation(6000));
    wait_for(&c, |p| p.phase == Phase::Ready && p.missed > 0);
    assert!(
        other
            .query_row(
                "SELECT sum(count) FROM gaps WHERE reason='QueueOrStorage'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap()
            > 0
    );
    c.stop();
    wait_for(&c, |p| p.phase == Phase::Stopped);
    let s = db(d.path());
    let before = count(&s, "SELECT count(*) FROM quota_observations");
    c.submit(observation(7000));
    assert_eq!(count(&s, "SELECT count(*) FROM quota_observations"), before);
}

fn guide_queries() -> Vec<&'static str> {
    include_str!("../../docs/ai-analysis-guide.md")
        .split("```sql")
        .skip(1)
        .map(|b| b.split("```").next().unwrap())
        .collect()
}

#[test]
fn guide_daily_composition_and_speed_queries_execute_read_only() {
    let (d, path) = fixture();
    fs::write(&path, sample()).unwrap();
    let mut s = db(d.path());
    scan(&mut s, d.path());
    let id: ingest::Id =
        s.db.query_row("SELECT account FROM usage_events", [], |r| r.get(0))
            .unwrap();
    let ro = Connection::open_with_flags(
        d.path().join("stats.sqlite3"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    ro.pragma_update(None, "query_only", true).unwrap();
    let statements = guide_queries();
    assert!(statements.len() >= 4);
    for (i, sql) in statements.iter().take(4).enumerate() {
        let mut statement = ro.prepare(sql).unwrap();
        assert!(statement.readonly());
        let mut rows = statement.query([id]).unwrap();
        let first = rows.next().unwrap();
        match i {
            0 => assert_eq!(first.unwrap().get::<_, i64>(3).unwrap(), 20),
            1 => assert_eq!(first.unwrap().get::<_, f64>(10).unwrap(), 0.9),
            2 => assert_eq!(first.unwrap().get::<_, f64>(3).unwrap(), 210.),
            _ => assert!(first.is_none()),
        }
        assert!(rows.next().unwrap().is_none());
    }
}

#[test]
fn delayed_parent_echo_prefers_native_response_in_both_orders() {
    let echo = header()
        + &row(
            8,
            "event_msg",
            json!({"type":"raw_response_completed","response_id":"PRIVATE3","token_usage":{
        "input_tokens":100,"cached_input_tokens":90,"output_tokens":20,"reasoning_output_tokens":5,"total_tokens":120},
        "guardian":{"parent_turn_id":"turnPRIVATE","model":"gpt-5.1"}}),
        );
    let child = header()
        .replace("\"user\"", "\"guardian_review\"")
        .replace("threadPRIVATE", "childPRIVATE")
        + &response(3, 20);
    for (a, b) in [(&echo, &child), (&child, &echo)] {
        let (dir, path) = fixture();
        let mut store = db(dir.path());
        fs::write(&path, a).unwrap();
        scan(&mut store, dir.path());
        fs::write(path.with_file_name("second.jsonl"), b).unwrap();
        scan(&mut store, dir.path());
        assert_eq!(count(&store, "SELECT count(*) FROM usage_events"), 1);
        assert_eq!(count(&store,"SELECT at_ms FROM usage_events WHERE NOT conflict AND NOT forwarded AND charge='Free'"),1767225603000);
        store.erase(0, 1767225603000).unwrap();
        drop(store);
        let mut store = db(dir.path());
        scan(&mut store, dir.path());
        assert_eq!(count(&store, "SELECT count(*) FROM usage_events"), 0);
    }

    let unscoped = |s: &str| s.replace("\"account_scoped\":true", "\"account_scoped\":false");
    for (parent, native) in [
        (echo.clone(), child.clone()),
        (unscoped(&echo), child.clone()),
        (echo.clone(), unscoped(&child)),
    ] {
        for (a, b) in [(&parent, &native), (&native, &parent)] {
            let (dir, path) = fixture();
            let mut store = db(dir.path());
            fs::write(&path, a).unwrap();
            scan(&mut store, dir.path());
            fs::write(path.with_file_name("b.jsonl"), b).unwrap();
            scan(&mut store, dir.path());
            store.erase(0, 1767225603000).unwrap();
            assert_eq!(count(&store, "SELECT count(*) FROM usage_events"), 0);
            drop(store);
            let mut store = db(dir.path());
            scan(&mut store, dir.path());
            assert_eq!(count(&store, "SELECT count(*) FROM usage_events"), 0);
            // The deleted native response may also arrive after the surviving echo.
            let (late, first) = fixture();
            let mut s = db(late.path());
            s.erase(0, 1767225603000).unwrap();
            fs::write(&first, a).unwrap();
            scan(&mut s, late.path());
            fs::write(first.with_file_name("second.jsonl"), b).unwrap();
            scan(&mut s, late.path());
            assert_eq!(count(&s, "SELECT count(*) FROM usage_events"), 0);
        }
    }
    let (dir, path) = fixture();
    let mut store = db(dir.path());
    for echo_first in [true, false] {
        let (mixed, ordinary) = fixture();
        let mut separate = db(mixed.path());
        if echo_first {
            fs::write(ordinary.with_file_name("review.jsonl"), &echo).unwrap();
        }
        fs::write(&ordinary, unscoped(&sample())).unwrap();
        scan(&mut separate, mixed.path());
        separate.erase(0, 1767225603000).unwrap();
        fs::write(ordinary.with_file_name("review.jsonl"), &echo).unwrap();
        scan(&mut separate, mixed.path());
        assert_eq!(
            count(
                &separate,
                "SELECT count(*) FROM usage_events WHERE role='Guardian'"
            ),
            1
        );
    }
    fs::write(&path, child).unwrap();
    scan(&mut store, dir.path());
    store.erase(0, 1767225603000).unwrap();
    fs::write(
        path.with_file_name("other.jsonl"),
        echo.replace("accountPRIVATE", "differentPRIVATE"),
    )
    .unwrap();
    scan(&mut store, dir.path());
    assert_eq!(count(&store, "SELECT count(*) FROM usage_events"), 1);
}

#[test]
fn t12_only_one_writer_can_collect_or_delete() {
    let (d, path) = fixture();
    let mut s = db(d.path());
    assert!(matches!(Store::open(d.path(), "test"), Err(Fault::Busy)));
    s.erase(0, 1767225603000).unwrap();
    drop(s);
    fs::write(&path, sample()).unwrap();
    let mut next = db(d.path());
    scan(&mut next, d.path());
    assert_eq!(count(&next, "SELECT count(*) FROM usage_events"), 0);
}

#[test]
fn t6_replacement_during_a_read_does_not_advance_the_new_file() {
    let (d, path) = fixture();
    let first = header() + &response(3, 20);
    let old = first + &row(5, "other", json!({})).repeat(2200);
    fs::write(&path, &old).unwrap();
    let mut s = db(d.path());
    let mut active = Scan::start(d.path(), &s, 0).unwrap();
    assert!(!active.step(&mut s).unwrap());
    fs::rename(&path, path.with_extension("old")).unwrap();
    let replacement = header() + &response(6, 40) + &row(5, "other", json!({})).repeat(2300);
    fs::write(&path, replacement).unwrap();
    while !active.step(&mut s).unwrap() {}
    scan(&mut s, d.path());
    assert_eq!(count(&s, "SELECT sum(output) FROM usage_events"), 60);
}

#[test]
fn t8_unknown_failure_persists_until_repair_and_never_publishes_a_baseline() {
    let (d, path) = fixture();
    fs::write(&path, sample() + "{invalid}\n").unwrap();
    let mut s = db(d.path());
    assert_eq!(scan(&mut s, d.path()).failed, 1);
    assert_eq!(scan(&mut s, d.path()).failed, 1);
    drop(s);
    let mut c = Collector::start(config(d.path()), || {}).unwrap();
    wait_for(&c, |p| {
        p.phase == Phase::Incomplete && p.failed > 0 && p.snapshot.measured.is_none()
    });
    fs::write(&path, sample()).unwrap();
    let mut sample = observation(6000);
    sample.live.as_mut().unwrap().windows[1]
        .as_mut()
        .unwrap()
        .seconds = Some(259200);
    c.submit(sample);
    wait_for(&c, |p| p.phase == Phase::Ready && p.failed == 0);
    c.stop();
    wait_for(&c, |p| p.phase == Phase::Stopped);
    assert_eq!(
        count(
            &db(d.path()),
            "SELECT minutes FROM quota_observations WHERE source='live'"
        ),
        4320
    );
}

#[test]
fn locked_or_lost_key_never_rebinds_database_to_another_device() {
    let (dir, path) = fixture();
    fs::write(&path, sample()).unwrap();
    let mut store = db(dir.path());
    scan(&mut store, dir.path());
    drop(store);
    fs::write(dir.path().join("stats.key"), [1; 32]).unwrap();
    assert!(matches!(Store::open(dir.path(), "test"), Err(Fault::Key)));
}

/// Explicit, offline-only validation. Ordinary tests never inspect user logs.
#[test]
#[ignore = "set STATS_REPLAY_HOME to a local Codex home and run this test explicitly"]
fn local_replay() {
    let root =
        PathBuf::from(std::env::var_os("STATS_REPLAY_HOME").expect("choose a read-only source"));
    let d = tempdir().unwrap();
    let mut s = db(d.path());
    let from = now() - 65 * DAY;
    let started = Instant::now();
    let mut first = Scan::start(&root, &s, from).unwrap();
    while !first.step(&mut s).unwrap() {}
    println!(
        "first scan: {} files, {} file/batch failures, {} decoded MiB, {} ms",
        first.done,
        first.failed,
        first.bytes / 1048576,
        started.elapsed().as_millis()
    );
    println!(
        "{} row errors, {} responses, {} quota observations, {} conflicting responses",
        count(&s, "SELECT coalesce(sum(errors),0) FROM ingestion_state"),
        count(&s, "SELECT count(*) FROM usage_events"),
        count(&s, "SELECT count(*) FROM quota_observations"),
        count(&s, "SELECT count(*) FROM usage_events WHERE conflict")
    );
    let started = Instant::now();
    let mut next = Scan::start(&root, &s, from).unwrap();
    while !next.step(&mut s).unwrap() {}
    println!(
        "incremental: {} changed files, {} decoded bytes, {} ms",
        next.done,
        next.bytes,
        started.elapsed().as_millis()
    );
    let until = now();
    for days in COMPARISON_DAYS {
        efficiency::tests::replay(&s.db, until, days);
    }
}
