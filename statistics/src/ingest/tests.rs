use super::*;
use serde_json::json;
use std::collections::HashMap;
use std::io::Cursor;

#[test]
fn plan_spelling_does_not_create_a_false_contract_boundary() {
    assert_eq!(plan("pro_lite"), Some("prolite"));
    assert_eq!(plan("prolite"), plan("pro_lite"));
    assert_ne!(plan("pro_lite"), plan("pro"));
    assert_eq!(plan("future-plan"), None);
}

fn line(kind: &str, payload: Value) -> String {
    format!(
        "{}\n",
        json!({"timestamp":"2026-01-01T00:00:00.123Z","type":kind,"payload":payload})
    )
}

fn session(id: &str, source: &str) -> String {
    line(
        "session_meta",
        json!({"id":id,"thread_source":source,"creator_account_id":"test-account",
        "account_scoped":true,"creator_user_id":"test-user","auth_mode":"chatgpt","cli_version":"0.100.0-alpha.3","source":"vscode"}),
    )
}

fn usage(n: i64) -> Value {
    json!({"input_tokens":0,"output_tokens":n,"total_tokens":n})
}

fn record(id: &str, n: i64, total: i64) -> String {
    line(
        "token_usage_record",
        json!({"response_id":id,"usage":usage(n),"thread_token_usage":usage(total)}),
    )
}

fn count(n: i64, total: i64) -> String {
    line(
        "event_msg",
        json!({"type":"token_count","info":{"total_token_usage":usage(total),"last_token_usage":usage(n)},
       "rate_limits":{"limit_id":"codex","plan_type":"plus","primary":{"window_minutes":10080,"used_percent":40,"resets_at":1767801600}}}),
    )
}

fn parse(bytes: &[u8], compressed: bool) -> Vec<Event> {
    let mut reader = stream(Cursor::new(bytes), compressed).unwrap();
    let mut parser = Checkpoint::default();
    let mut result = Vec::new();
    let mut buf = Vec::new();
    while let Some(row) = read_row(&mut reader, &mut buf).unwrap() {
        parser.accept(&Keys::new([1; 32]), row, &mut |event| result.push(event));
    }
    result
}

fn unique(events: &[Event]) -> Vec<Response> {
    let mut seen = HashMap::new();
    for event in events {
        if let Event::Response(r) = event {
            let entry = seen
                .entry((r.account, r.id))
                .or_insert_with(|| Some(r.clone()));
            if entry
                .as_ref()
                .is_some_and(|old| reconcile(&old.tokens, &r.tokens) == Match::Conflict)
            {
                *entry = None;
            }
        }
    }
    seen.into_values().flatten().collect()
}

#[test]
fn t1_stream_replay_compression_and_legacy_overlap() {
    let data = session("thread", "user") + &record("r1", 30, 30) + &count(30, 30);
    let mut events = parse(data.as_bytes(), false);
    let compressed = zstd::stream::encode_all(data.as_bytes(), 1).unwrap();
    assert_eq!(events, parse(&compressed, true));
    events.extend(parse(data.as_bytes(), false));
    assert_eq!(unique(&events).len(), 1);
    assert!(events
        .iter()
        .any(|e| matches!(e,Event::Quota(q) if q.minutes==10080 && q.used==40.0)));
    assert!(!events.iter().any(|e| matches!(e, Event::Legacy { .. })));
}

#[test]
fn t2_only_new_output_in_branch_and_subagent() {
    let parent = session("parent", "user") + &record("r1", 100, 100);
    let child = line(
        "session_meta",
        json!({"id":"child","forked_from_id":"parent","history_base":{"thread_id":"parent","end_ordinal_exclusive":30},"creator_account_id":"test-account","creator_user_id":"test-user","account_scoped":true}),
    ) + &session("parent", "user")
        + &line(
            "token_usage_record",
            json!({"thread_id":"parent","response_id":"copied","usage":usage(100)}),
        )
        + &count(100, 100)
        + &line(
            "token_usage_record",
            json!({"thread_id":"child","response_id":"r2","usage":usage(30),"thread_token_usage":usage(130)}),
        );
    let mut events = parse(parent.as_bytes(), false);
    events.extend(parse(child.as_bytes(), false));
    assert!(!events.iter().any(|e| matches!(e, Event::Quota(_))));
    let rows = unique(&events);
    assert_eq!(rows.iter().map(|r| r.tokens.output).sum::<i64>(), 130);
    assert!(rows
        .iter()
        .any(|r| r.continuity == Continuity::Inherited && r.tokens.output == 30));
    let sub = session("sub", "subagent")
        + &line("turn_context", json!({"turn_id":"s","auth_mode":"chatgpt"}))
        + &record("r3", 12, 12);
    assert_eq!(
        unique(&parse(sub.as_bytes(), false))[0].charge(),
        Charge::Included
    );
}

#[test]
fn t3_missing_id_and_conflicting_numbers_are_distinct() {
    let data =
        session("thread", "user") + &record("r", 1, 1) + &record("r", 2, 2) + &record("", 3, 3);
    let events = parse(data.as_bytes(), false);
    assert!(unique(&events).is_empty());
    assert!(events
        .iter()
        .any(|e| matches!(e, Event::Problem(_, _, Issue::MissingId))));
    let other = line(
        "session_meta",
        json!({"id":"thread","creator_account_id":"different","creator_user_id":"user","account_scoped":true}),
    ) + &record("r", 9, 9);
    let mut both = events;
    both.extend(parse(other.as_bytes(), false));
    assert_eq!(unique(&both).len(), 1);
}

#[test]
fn t4_review_requires_authentication_evidence() {
    let turn = line("turn_context", json!({"turn_id":"t","auth_mode":"chatgpt"}));
    let data = session("ordinary", "user")
        + &turn
        + &record("a", 80, 80)
        + &line(
            "event_msg",
            json!({"type":"raw_response_completed","guardian":{"parent_turn_id":"t","model":"gpt-5"},"response_id":"b","auth_mode":"chatgpt","token_usage":usage(20)}),
        );
    let mut events = parse(data.as_bytes(), false);
    assert_eq!(
        unique(&events).iter().map(|r| r.tokens.output).sum::<i64>(),
        100
    );
    let child = session("review", "guardian_review") + &turn + &record("b", 20, 20);
    events.extend(parse(child.as_bytes(), false));
    let rows = unique(&events);
    assert_eq!(rows.iter().map(|r| r.tokens.output).sum::<i64>(), 100);
    assert_eq!(
        rows.iter()
            .filter(|r| r.charge() == Charge::Included)
            .map(|r| r.tokens.output)
            .sum::<i64>(),
        80
    );
    assert_eq!(
        rows.iter().filter(|r| r.charge() == Charge::Free).count(),
        1
    );
    let unknown = session("review", "guardian_review") + &record("c", 20, 20);
    assert_eq!(
        unique(&parse(unknown.as_bytes(), false))[0].charge(),
        Charge::Unknown
    );
    let api = session("api", "guardian_review")
        + &line("turn_context", json!({"turn_id":"t","auth_mode":"api_key"}))
        + &record("d", 20, 20);
    assert_eq!(
        unique(&parse(api.as_bytes(), false))[0].charge(),
        Charge::Separate
    );
}

#[test]
fn t5_nested_tokens_and_attributed_settings() {
    let data = session("one", "user")
        + &line(
            "event_msg",
            json!({"type":"thread_settings_applied","thread_settings":{"model":"gpt-5","service_tier":"priority","reasoning_effort":"low"}}),
        )
        + &line(
            "turn_context",
            json!({"turn_id":"t1","effort":"persistent"}),
        )
        + &line(
            "token_usage_record",
            json!({"turn_id":"t1","response_id":"r","model":"gpt-5.1","usage":{
            "input_tokens":100,"cached_input_tokens":90,"output_tokens":20,"reasoning_output_tokens":5,"total_tokens":120}}),
        );
    let r = unique(&parse(data.as_bytes(), false)).remove(0);
    assert_eq!(r.tokens.new_input(), Some(10));
    assert_eq!(r.tokens.cached_fraction(), Some(0.9));
    assert_eq!(r.tokens.total, Some(120));
    assert_eq!(r.tokens.write, None);
    assert_eq!(r.conditions.model.value.as_deref(), Some("gpt-5.1"));
    assert_eq!(r.conditions.model.source, Origin::Response);
    assert_eq!(r.conditions.tier.source, Origin::Settings);
    assert_eq!(r.conditions.persistent, Some(true));
    assert_eq!(r.conditions.effort.source, Origin::Turn);
    assert_eq!(r.at, 1767225600123);
}

#[test]
fn arbitrary_strings_are_not_a_diagnostic_or_checkpoint() {
    let data = line(
        "session_meta",
        json!({"id":"PRIVATE","originator":"PRIVATE","cli_version":"PRIVATE","source":"PRIVATE","creator_account_id":"PRIVATE","instructions":"PRIVATE"}),
    ) + &line(
        "turn_context",
        json!({"turn_id":"PRIVATE","model":"gpt-5-PRIVATE","effort":"PRIVATE","service_tier":"PRIVATE","cwd":"PRIVATE"}),
    ) + &line(
        "event_msg",
        json!({"type":"item_completed","item":{"id":"PRIVATE","type":"PRIVATE","arguments":"PRIVATE"}}),
    ) + &record("PRIVATE", 10, 10)
        + "{bad PRIVATE}\n"
        + record("unfinished", 10, 20).trim_end();
    let mut state = Checkpoint::default();
    let mut reader = Cursor::new(data.as_bytes());
    let mut buf = Vec::new();
    let mut events = Vec::new();
    while let Some(row) = read_row(&mut reader, &mut buf).unwrap() {
        state.accept(&Keys::new([4; 32]), row, &mut |event| events.push(event));
    }
    assert!(!format!("{events:?}{}", serde_json::to_string(&state).unwrap()).contains("PRIVATE"));
    assert_eq!(unique(&events).len(), 1);
    assert!(state.offset < data.len() as u64);
    assert_eq!(state.errors, 1);
}

#[test]
fn legacy_deltas_require_continuity_and_never_enter_primary_series() {
    let data = session("old", "user")
        + &count(10, 50)
        + &count(5, 55)
        + &count(5, 55)
        + &count(5, 45)
        + &count(8, 58);
    let events = parse(data.as_bytes(), false);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Event::Legacy { .. }))
            .count(),
        1
    );
    assert!(unique(&events).is_empty());
}

#[test]
fn matching_plan_evidence_survives_restart_but_not_a_different_usage() {
    let log = line(
        "session_meta",
        json!({"id":"thread","account_scoped":true,"creator_user_id":"u","creator_account_id":"a","thread_source":"guardian_review"}),
    ) + &line("turn_context", json!({"turn_id":"t"}))
        + &record("one", 20, 20);
    let mut state = Checkpoint::default();
    let mut events = Vec::new();
    for chunk in [log, count(20, 20) + &record("two", 10, 30) + &count(11, 31)] {
        let mut reader = Cursor::new(chunk.as_bytes());
        let mut buf = Vec::new();
        while let Some(row) = read_row(&mut reader, &mut buf).unwrap() {
            state.accept(&Keys::new([2; 32]), row, &mut |event| events.push(event));
        }
        state = serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
    }
    assert!(unique(&events)
        .iter()
        .all(|r| r.charge() == Charge::Unknown));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event,
                Event::PlanEcho {
                    role: Role::Guardian,
                    ..
                }
            ))
            .count(),
        1
    );
}

#[test]
fn different_quota_slots_and_absent_fields() {
    let log = session("thread", "user")
        + &record("one", 0, 0)
        + &line(
            "event_msg",
            json!({"type":"token_count","rate_limits":{
        "limit_id":"codex","secondary":{"window_minutes":10080,"used_percent":0},"primary":{"window_minutes":300,"used_percent":7}}}),
        );
    let events = parse(log.as_bytes(), false);
    assert!(events.iter().any(
        |e| matches!(e,Event::Quota(q) if q.minutes==10080 && q.used==0.0 && q.reset.is_none())
    ));
    assert!(events
        .iter()
        .any(|e| matches!(e,Event::Quota(q) if q.minutes==300 && q.used==7.0)));
    let r = unique(&events).remove(0);
    assert_eq!(r.conditions, Conditions::default());
    assert!(r.tokens.cached_fraction().is_none());
    assert_ne!(
        Keys::new([1; 32]).id("turn", b"sample"),
        Keys::new([1; 32]).id("thread", b"sample")
    );
}

#[test]
fn unscoped_creator_changes_and_stale_echo_never_confirm_auth() {
    let data = line(
        "session_meta",
        json!({"id":"one","creator_account_id":"a","creator_user_id":"u","auth_mode":"chatgpt","thread_source":"user"}),
    ) + &record("first", 20, 20)
        + &line(
            "turn_context",
            json!({"turn_id":"t","account_id":"other","auth_mode":"api_key"}),
        )
        + &record("second", 20, 40);
    let rows = unique(&parse(data.as_bytes(), false));
    assert!(rows
        .iter()
        .any(|r| r.account == UNKNOWN_ACCOUNT && r.auth == Auth::Unknown));
    assert!(rows
        .iter()
        .any(|r| r.account != UNKNOWN_ACCOUNT && r.charge() == Charge::Separate));
    let scoped = session("one", "guardian_review")
        + &line("turn_context", json!({"turn_id":"t"}))
        + &record("first", 20, 20)
        + &count(20, 20).replace("1767801600", "1767225600")
        + &record("second", 20, 40)
        + &line("turn_context", json!({"turn_id":"b"}))
        + &count(20, 40);
    assert!(!parse(scoped.as_bytes(), false)
        .iter()
        .any(|e| matches!(e, Event::PlanEcho { .. })));
}

#[test]
fn modern_format_supersedes_legacy_even_with_invalid_id_and_keeps_overage() {
    let log = session("thread", "user")
        + &count(1, 1)
        + &count(1, 2)
        + &record("", 1, 3)
        + &count(1, 3).replace("40", "101");
    let e = parse(log.as_bytes(), false);
    assert!(e.iter().any(|e| matches!(e, Event::Modern { .. })));
    assert!(e
        .iter()
        .any(|e| matches!(e,Event::Quota(q) if q.used==101.0)));
}

#[test]
fn delayed_guardian_cannot_borrow_a_different_turns_scope() {
    let log = session("thread", "user")
        + &line(
            "turn_context",
            json!({"turn_id":"new","account_id":"other","auth_mode":"chatgpt"}),
        )
        + &line(
            "event_msg",
            json!({"type":"raw_response_completed","guardian":{"parent_turn_id":"old"},"response_id":"late","token_usage":usage(1)}),
        );
    let response = unique(&parse(log.as_bytes(), false)).remove(0);
    assert_eq!(
        response.account,
        Keys::new([1; 32])
            .log_account(&json!("test-account"))
            .unwrap()
    );
    assert_eq!(response.auth, Auth::Unknown);
}

#[test]
fn frozen_turn_wins_over_following_thread_snapshot_but_expires() {
    let log = session("thread", "user")
        + &line(
            "turn_context",
            json!({"turn_id":"first","model":"gpt-5","effort":"persistent"}),
        )
        + &line(
            "event_msg",
            json!({"type":"thread_settings_applied","thread_settings":{"model":"gpt-5.1","reasoning_effort":"low","service_tier":"priority"}}),
        )
        + &record("first", 1, 1)
        + &line("event_msg", json!({"type":"task_started","turn_id":"next"}))
        + &record("next", 2, 3);
    let mut rows = unique(&parse(log.as_bytes(), false));
    rows.sort_by_key(|r| r.tokens.output);
    assert_eq!(rows[0].conditions.persistent, Some(true));
    assert_eq!(rows[0].conditions.model.value.as_deref(), Some("gpt-5"));
    assert_eq!(rows[0].conditions.tier.value.as_deref(), Some("priority"));
    assert_eq!(rows[1].conditions.persistent, Some(false));
    assert_eq!(rows[1].conditions.model.value.as_deref(), Some("gpt-5.1"));
}

#[test]
fn large_compaction_history_is_skipped_without_retaining_the_payload() {
    let mut input = Cursor::new(format!(
        "{{\"timestamp\":\"2026-01-01T00:00:00Z\",\"type\":\"compacted\",\"payload\":\"{}\"}}\n",
        "x".repeat(5 * 1024 * 1024)
    ));
    let mut reader = stream(&mut input, false).unwrap();
    let mut buf = Vec::new();
    let row = read_row(&mut reader, &mut buf).unwrap().unwrap();
    let mut cp = Checkpoint::default();
    cp.accept(&Keys::new([0; 32]), row, &mut |_| {
        panic!("unexpected event")
    });
    assert!(buf.len() <= 64 * 1024);
    assert!(cp.offset > 5 * 1024 * 1024);
    assert_eq!(cp.errors, 0);
}

#[test]
fn canonical_fast_path_handles_the_optional_rollout_ordinal() {
    for kind in ["compacted", "response_item"] {
        for ordinal in ["", r#","ordinal":12345"#] {
            let prefix = format!(
                r#"{{"timestamp":"2026-01-01T00:00:00.000Z"{ordinal},"type":"{kind}","payload":"#
            );
            assert!(irrelevant(prefix.as_bytes()));
        }
    }
    assert!(!irrelevant(br#"{"timestamp":"2026-01-01T00:00:00Z","ordinal":1,"type":"token_usage_record","payload":{"type":"compacted","#));
}
