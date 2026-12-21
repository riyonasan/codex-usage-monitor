use super::*;
use crate::DEFAULT_COMPARISON_DAYS as DAYS;
use crate::{ingest::Quota, store::Store};
use rusqlite::OpenFlags;
use tempfile::{tempdir, TempDir};

const ACCOUNT: Id = [9; 16];
const END: i64 = 6 * DAY;
fn point(db: &mut Connection, at: i64, used: f64) {
    let tx = db.transaction().unwrap();
    store::quota(
        &tx,
        &Quota {
            account: ACCOUNT,
            at,
            plan: Some("plus"),
            minutes: WEEK,
            used,
            reset: Some(8 * DAY),
        },
        "live",
    )
    .unwrap();
    store::invalidate(&tx).unwrap();
    tx.commit().unwrap();
}

fn output(db: &mut Connection, at: i64, id: i64, model: Option<&str>, tokens: i64) {
    let tx = db.transaction().unwrap();
    tx.execute(
        "INSERT INTO usage_events(
        account,response,thread,at_ms,input,cached,output,continuity,role,auth,charge,rule,
        model,effort,tier,persistent,model_source,effort_source,tier_source,mode_source,cli_source)
        VALUES(?1,?2,zeroblob(16),?3,?4,?5,?6,'Continuous','User','ChatGpt','Included',1,
        ?7,'high','default',0,'Turn','Turn','Turn','Turn','Unknown')",
        params![
            ACCOUNT,
            (id as i128).to_be_bytes(),
            at,
            tokens * 10,
            tokens * 9,
            tokens,
            model
        ],
    )
    .unwrap();
    store::invalidate(&tx).unwrap();
    tx.commit().unwrap();
}
fn example() -> (TempDir, Store) {
    let d = tempdir().unwrap();
    let mut s = Store::open(d.path(), "test").unwrap();
    for i in 0..=5 {
        point(&mut s.db, (i + 1) * DAY, (i * 10) as f64);
    }
    for (i, tok) in [600000, 200000, 300000, 500000, 300000]
        .into_iter()
        .enumerate()
    {
        output(
            &mut s.db,
            (i as i64 + 2) * DAY,
            i as i64,
            Some(if i == 0 { "gpt-5.1" } else { "gpt-5.2" }),
            tok,
        );
    }
    (d, s)
}
fn snapshot(s: &mut Store) -> Snapshot {
    Calculator::default()
        .calculate(&mut s.db, ACCOUNT, "plus", END, true, DAYS)
        .unwrap()
}
fn close(a: f64, b: f64) {
    assert!((a - b).abs() < 1e-7, "{a} != {b}");
}

#[test]
fn switching_lookback_rebuilds_both_baselines_at_the_same_endpoint() {
    let dir = tempdir().unwrap();
    let mut s = Store::open(dir.path(), "test").unwrap();
    let start = 30 * DAY;
    let end = start + DAY / 2;
    // Distinct weekly deadlines, including references exactly at each cutoff.
    for (ago, tokens) in [
        (29, 9000),
        (28, 5000),
        (21, 4000),
        (14, 3000),
        (8, 2000),
        (7, 1000),
        (5, 1000),
        (3, 1000),
        (0, 1500),
    ] {
        let t = start - ago * DAY;
        for (at, used) in [(t, 0.), (t + DAY / 2, 10.)] {
            point(&mut s.db, at, used);
            s.db.execute(
                "UPDATE quota_observations SET reset_ms=?1 WHERE at_ms=?2",
                [t + DAY, at],
            )
            .unwrap();
        }
        output(&mut s.db, t + DAY / 2, ago, Some("gpt-5.2"), tokens);
    }
    let mut calc = Calculator::default();
    for (days, count, total) in [
        (28, 7, 17000.),
        (7, 3, 3000.),
        (14, 5, 8000.),
        (28, 7, 17000.),
    ] {
        let snap = calc
            .calculate(&mut s.db, ACCOUNT, "plus", end, true, days)
            .unwrap();
        assert_eq!((snap.start, snap.end, snap.pt), (start, end, 10.));
        assert_eq!((snap.references, snap.matched), (count, count));
        close(snap.measured.unwrap().value, 150.);
        let expected = 1500. * 100. * count as f64 / total;
        close(snap.overall.unwrap().value, expected);
        close(snap.adjusted.unwrap().value, expected);
        let first: i64 =
            s.db.query_row(
                "SELECT min(start_ms) FROM intervals WHERE NOT current",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(first, start - i64::from(days) * DAY);
    }
    // A shorter period cannot borrow an older match to avoid showing a hold.
    s.db.execute(
        "UPDATE usage_events SET model='gpt-5.1' WHERE at_ms=?1",
        [end - 5 * DAY],
    )
    .unwrap();
    let short = calc
        .calculate(&mut s.db, ACCOUNT, "plus", end, true, 7)
        .unwrap();
    assert_eq!(
        (short.hold, short.matched, short.references),
        (Hold::FewMatches, 2, 3)
    );
    assert!(short.adjusted.is_none());
    close(short.overall.unwrap().value, 150.);
    let long = calc
        .calculate(&mut s.db, ACCOUNT, "plus", end, true, 14)
        .unwrap();
    assert_eq!(
        (long.hold, long.matched, long.references),
        (Hold::Ready, 4, 5)
    );
}

#[test]
fn late_live_confirmation_rebuilds_the_interval_without_removing_raw_data() {
    let dir = tempdir().unwrap();
    let mut s = Store::open(dir.path(), "test").unwrap();
    let noon = 2 * DAY;
    for (at, used) in [
        (DAY, 30.),
        (noon, 32.),
        (noon + 1000, 29.),
        (noon + 2000, 32.),
        (END, 40.),
    ] {
        point(&mut s.db, at, used);
    }
    s.db.execute(
        "UPDATE quota_observations SET source='log' WHERE at_ms>?1 AND at_ms<?2",
        [noon, END],
    )
    .unwrap();
    output(&mut s.db, noon, 1, Some("gpt-5.2"), 20000);
    output(&mut s.db, END, 2, Some("gpt-5.2"), 80000);
    let mut calc = Calculator::default();
    let before = calc
        .calculate(&mut s.db, ACCOUNT, "plus", END, true, 7)
        .unwrap();
    assert_eq!((before.start, before.pt), (noon + 1000, 11.));
    point(&mut s.db, noon + 60000, 32.);
    let after = calc
        .calculate(&mut s.db, ACCOUNT, "plus", END, true, 7)
        .unwrap();
    assert_eq!((after.start, after.pt), (DAY, 10.));
    close(after.measured.unwrap().value, 10000.);
    let retained: i64 =
        s.db.query_row(
            "SELECT count(*) FROM quota_observations WHERE source='log' AND used=29",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(retained, 1);
}

#[test]
fn t10_parallel_elapsed_is_union_and_unknown_is_not_idle() {
    assert_eq!(
        elapsed_times([(Some(0), Some(8)), (Some(5), Some(10)), (Some(11), None)]),
        (10, 13, 1)
    );
    assert_eq!(
        elapsed_times([(Some(0), Some(0)), (Some(2), Some(1))]),
        (0, 0, 1)
    );
}

#[test]
fn t11_small_delta_and_mixed_models_never_allocate_shared_cost() {
    let d = tempdir().unwrap();
    let mut s = Store::open(d.path(), "test").unwrap();
    point(&mut s.db, DAY, 1.);
    point(&mut s.db, END, 2.);
    output(&mut s.db, END, 1, Some("gpt-5.1"), 100);
    output(&mut s.db, END, 2, Some("gpt-5.2"), 200);
    let held = snapshot(&mut s);
    assert_eq!(held.hold, Hold::Measuring);
    assert!(held.measured.is_none() && held.adjusted.is_none());
    point(&mut s.db, END + 1, 7.);
    let a = Calculator::default()
        .calculate(&mut s.db, ACCOUNT, "plus", END + 1, true, DAYS)
        .unwrap();
    close(a.measured.unwrap().value, 50.);
    assert!(a.adjusted.is_none() && a.provisional);
    point(&mut s.db, END + 2, 12.);
    let b = Calculator::default()
        .calculate(&mut s.db, ACCOUNT, "plus", END + 2, true, DAYS)
        .unwrap();
    assert_eq!(b.pt, 10.);
    assert_eq!(b.hold, Hold::Unobserved);
}

#[test]
fn t13_example_and_quantization_include_only_uncancelled_endpoints() {
    let (_dir, mut s) = example();
    let snap = snapshot(&mut s);
    assert_eq!((snap.references, snap.matched, snap.dates), (4, 3, 3));
    assert_eq!(snap.hold, Hold::Ready);
    assert!(!snap.provisional && !snap.shifted);
    let a = snap.measured.unwrap();
    close(a.value, 30000.);
    close(a.low, 300000. / 11.);
    close(a.high, 300000. / 9.);
    close(snap.overall.unwrap().value, 75.);
    let b = snap.adjusted.unwrap();
    close(b.value, 90.);
    close(b.low, 100. * 300000. / 11. * 29. / 1000000.);
    close(b.high, 100. * 300000. / 9. * 31. / 1000000.);
    assert!(b.low < 100. && b.high > 100.);
    assert_eq!(snap.at(END + STALE_MS).hold, Hold::Stale);
    assert!(snap.at(END + STALE_MS).adjusted.is_none());
}

#[test]
fn t14_hold_reasons_do_not_substitute_a_or_a_neutral_index() {
    for (sql, why, a) in [
        (
            "UPDATE usage_events SET model='gpt-5.1' WHERE at_ms=259200000",
            Hold::FewMatches,
            true,
        ),
        (
            "UPDATE usage_events SET model=NULL WHERE at_ms=518400000",
            Hold::Settings,
            true,
        ),
        (
            "UPDATE usage_events SET cached=NULL WHERE at_ms=518400000",
            Hold::Inputs,
            true,
        ),
        (
            "UPDATE usage_events SET charge='Unknown',auth='Unknown' WHERE at_ms=518400000",
            Hold::Charge,
            true,
        ),
        (
            "UPDATE usage_events SET output=0 WHERE at_ms<518400000",
            Hold::ZeroBaseline,
            true,
        ),
        (
            "UPDATE usage_events SET output=0 WHERE at_ms=518400000",
            Hold::ZeroOutput,
            true,
        ),
        (
            "UPDATE usage_events SET charge='Separate' WHERE at_ms=518400000",
            Hold::Unobserved,
            false,
        ),
        (
            "UPDATE usage_events SET charge='Free' WHERE at_ms=518400000",
            Hold::Unobserved,
            false,
        ),
        (
            "UPDATE usage_events SET conflict=1 WHERE at_ms=518400000",
            Hold::Gap,
            false,
        ),
        (
            "UPDATE quota_observations SET used=1,reset_ms=950400000 WHERE at_ms=518400000",
            Hold::Measuring,
            false,
        ),
        (
            "INSERT INTO gaps VALUES(518400000,518400000,zeroblob(16),'Unsynced',1)",
            Hold::Unsynced,
            false,
        ),
        (
            "INSERT INTO gaps VALUES(518400000,518400000,zeroblob(16),'External',1)",
            Hold::External,
            false,
        ),
    ] {
        let (_dir, mut s) = example();
        s.db.execute(sql, []).unwrap();
        let snap = snapshot(&mut s);
        assert_eq!(snap.hold, why, "{sql}");
        assert_eq!(snap.measured.is_some(), a, "{sql}");
        assert!(snap.adjusted.is_none(), "{sql}");
    }
}

#[test]
fn unconfirmed_is_provisional_and_only_corroborated_non_reviews_can_support_comparison() {
    let (_dir, mut s) = example();
    s.db.execute(
        "UPDATE usage_events SET auth='Unknown',charge='Unknown',plan_echo=1",
        [],
    )
    .unwrap();
    let snap = snapshot(&mut s);
    assert!(snap.provisional && snap.adjusted.is_some());
    let confirmed = Calculator::default()
        .calculate(&mut s.db, ACCOUNT, "plus", END, false, DAYS)
        .unwrap();
    assert!(confirmed.measured.is_none() && confirmed.adjusted.is_none());
    s.db.execute(
        "UPDATE usage_events SET role='Guardian' WHERE at_ms=?1",
        [END],
    )
    .unwrap();
    assert_eq!(snapshot(&mut s).hold, Hold::Charge);
}

#[test]
fn ratios_and_missing_major_categories_are_checked_individually() {
    let mix = |shares: &[(&str, u128)], fresh, cached| {
        let mut v = Usage {
            output: 100,
            fresh,
            cached,
            ..Usage::default()
        };
        for &(k, n) in shares {
            v.mix.insert((Some(k.into()), None, None, None), n);
        }
        v
    };
    let a = mix(&[("a", 90), ("b", 10)], 100, 100);
    assert!(a.comparable(&mix(&[("a", 75), ("b", 25)], 67, 150)));
    assert!(!a.comparable(&mix(&[("a", 74), ("b", 26)], 67, 150)));
    assert!(!a.comparable(&mix(&[("a", 100)], 100, 100)));
    assert!(!a.comparable(&mix(&[("a", 90), ("b", 10)], 66, 150)));
    assert!(!a.comparable(&mix(&[("a", 90), ("b", 10)], 100, 151)));
    let z = mix(&[("a", 90), ("b", 10)], 0, 100);
    assert!(z.comparable(&z) && !a.comparable(&z) && !z.comparable(&a));
}

#[test]
fn shifted_matches_remain_disjoint_and_two_dates_are_required() {
    for spacing in [DAY / 2, 1000] {
        let d = tempdir().unwrap();
        let mut s = Store::open(d.path(), "test").unwrap();
        for i in 0..=11 {
            let t = DAY + i * spacing;
            point(&mut s.db, t, (i * 5) as f64);
            if i > 0 {
                output(
                    &mut s.db,
                    t,
                    i,
                    Some(if matches!(i, 6 | 9) {
                        "gpt-5.1"
                    } else {
                        "gpt-5.2"
                    }),
                    if i < 10 { 1000 } else { 1250 },
                );
            }
        }
        let a = Calculator::default()
            .calculate(&mut s.db, ACCOUNT, "plus", DAY + 11 * spacing, true, DAYS)
            .unwrap();
        if spacing == 1000 {
            assert!(a.adjusted.is_none());
            s.db.execute("UPDATE usage_events SET model='gpt-5.2'", [])
                .unwrap();
            let b = Calculator::default()
                .calculate(&mut s.db, ACCOUNT, "plus", DAY + 11 * spacing, true, DAYS)
                .unwrap();
            assert_eq!(b.hold, Hold::FewDays);
        } else {
            assert!(a.shifted && a.matched == 3 && a.references == 4);
            close(a.adjusted.unwrap().value, 125.);
            let overlap:i64=s.db.query_row("SELECT count(*) FROM intervals a JOIN intervals b ON a.end_ms<b.end_ms AND a.end_ms>b.start_ms WHERE a.similar AND (b.similar OR b.current)",[],|r|r.get(0)).unwrap();
            assert_eq!(overlap, 0);
        }
    }
}

#[test]
fn retry_can_replace_blocking_fixed_match() {
    let d = tempdir().unwrap();
    let mut s = Store::open(d.path(), "test").unwrap();
    let at = |i: i64| DAY + i * DAY / 3;
    for i in 0..=16 {
        point(&mut s.db, at(i), 5. * i as f64);
        if i > 0 {
            let model = if matches!(i, 3 | 8..=14) {
                "gpt-5.1"
            } else {
                "gpt-5.2"
            };
            output(&mut s.db, at(i), i, Some(model), 1000);
        }
    }
    let snap = Calculator::default()
        .calculate(&mut s.db, ACCOUNT, "plus", at(16), true, DAYS)
        .unwrap();
    assert_eq!(snap.matched, 3);
    assert_eq!(snap.hold, Hold::Ready);
    let fixed: bool =
        s.db.query_row(
            "SELECT similar FROM intervals WHERE end_ms=?1",
            [at(6)],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!fixed);
}

#[test]
fn zero_all_interval_baseline_does_not_suppress_a_valid_adjusted_rate() {
    let (_dir, s) = example();
    let mut periods = Calculator::default()
        .samples(&s.db, ACCOUNT, "plus", END, true, DAYS)
        .unwrap();
    for sample in &mut periods[1..4] {
        sample.range.regular = false;
    }
    let zero = periods.last_mut().unwrap();
    zero.usage.output = 0;
    zero.quality = Hold::ZeroOutput;
    let (result, _) = compare(&periods, true, true);
    assert!(result.overall.is_none() && result.measured.is_some());
    close(result.adjusted.unwrap().value, 90.);
    assert_eq!(result.hold, Hold::Ready);
    assert!(result.shifted);
}

#[test]
fn non_uniform_ref_points_are_summed_before_division() {
    let d = tempdir().unwrap();
    let mut s = Store::open(d.path(), "test").unwrap();
    for (i, n) in [0., 10., 20., 40., 50.].into_iter().enumerate() {
        let t = (i as i64 + 1) * DAY;
        point(&mut s.db, t, n);
        if i > 0 {
            output(&mut s.db, t, i as i64, Some("gpt-5.1"), 1000);
        }
    }
    let a = Calculator::default()
        .calculate(&mut s.db, ACCOUNT, "plus", 5 * DAY, true, DAYS)
        .unwrap();
    close(a.overall.unwrap().value, 100. * 40. / 30.);
    close(a.adjusted.unwrap().value, 100. * 40. / 30.);
}

#[test]
fn t17_read_only_guide_recomputes_before_and_after_late_events_and_deletion() {
    let (dir, mut s) = example();
    let mut calc = Calculator::default();
    let ro = Connection::open_with_flags(
        dir.path().join("stats.sqlite3"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    ro.pragma_update(None, "query_only", true).unwrap();
    let sql = include_str!("../../../docs/ai-analysis-guide.md")
        .split("```sql")
        .nth(5)
        .unwrap()
        .split("```")
        .next()
        .unwrap();
    let mut stmt = ro.prepare(sql).unwrap();
    assert!(stmt.readonly());
    let mut verify = |s: &mut Store, value: f64| {
        let snap = calc
            .calculate(&mut s.db, ACCOUNT, "plus", END, true, DAYS)
            .unwrap();
        let a = snap.measured.unwrap();
        let b = snap.adjusted.unwrap();
        close(a.value, value);
        let mut rows = stmt.query([ACCOUNT]).unwrap();
        let row = rows.next().unwrap().unwrap();
        for (i, x) in [
            (0, a.value),
            (1, snap.overall.unwrap().value),
            (2, b.value),
            (9, a.low),
            (10, a.high),
            (11, b.low),
            (12, b.high),
        ] {
            close(row.get(i).unwrap(), x);
        }
        assert_eq!(row.get::<_, i64>(3).unwrap(), 5 * DAY);
        assert_eq!(row.get::<_, i64>(4).unwrap(), END);
        assert_eq!(row.get::<_, i64>(6).unwrap(), snap.matched as i64);
        assert_eq!(row.get::<_, i64>(7).unwrap(), snap.dates as i64);
        assert_eq!(row.get::<_, i64>(13).unwrap(), snap.references as i64);
        assert!(rows.next().unwrap().is_none());
    };
    verify(&mut s, 30000.);
    // A later server observation and future response cannot change this result.
    point(&mut s.db, END + 1000, 75.);
    output(&mut s.db, END + 1, 77, Some("gpt-5.2"), 999999);
    verify(&mut s, 30000.);
    output(&mut s.db, END - 1, 78, Some("gpt-5.2"), 30000);
    assert_eq!(
        s.db.query_row("SELECT count(*) FROM intervals", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    verify(&mut s, 33000.);
    s.db.execute(
        "UPDATE usage_events SET charge='Free' WHERE at_ms=?1",
        [END - 1],
    )
    .unwrap();
    verify(&mut s, 30000.);
    s.erase(END - 1, END).unwrap();
    assert!(stmt.query([ACCOUNT]).unwrap().next().unwrap().is_none());
    assert!(calc
        .calculate(&mut s.db, ACCOUNT, "plus", END, true, DAYS)
        .unwrap()
        .adjusted
        .is_none());
}

#[test]
fn account_or_contract_switch_drops_cached_comparison() {
    for sql in [
        "UPDATE quota_observations SET plan='team' WHERE at_ms=345600000",
        "UPDATE quota_observations SET plan='team',minutes=300 WHERE at_ms=345600000",
        "UPDATE quota_observations SET plan='team',minutes=300,source='log' WHERE at_ms=345600000",
        "UPDATE quota_observations SET account=zeroblob(16) WHERE at_ms=345600000",
    ] {
        let (_dir, mut s) = example();
        let mut calc = Calculator::default();
        assert!(calc
            .calculate(&mut s.db, ACCOUNT, "plus", END, true, DAYS)
            .unwrap()
            .adjusted
            .is_some());
        s.db.execute(sql, []).unwrap();
        let snap = calc
            .calculate(&mut s.db, ACCOUNT, "plus", END, true, DAYS)
            .unwrap();
        assert!(snap.measured.is_some() && snap.adjusted.is_none() && snap.references == 0);
    }
}

/// Local replay reports aggregates only. Evaluate each new high once, as of
/// that observation. Do not use future observations to confirm a reversal.
pub(crate) fn replay(db: &Connection, until: i64, days: u32) {
    use std::time::Instant;
    let Ok((id,plan))=db.query_row(
        "SELECT account,plan FROM quota_observations WHERE minutes=10080 AND account<>zeroblob(16) AND plan IS NOT NULL AND at_ms<=?1 ORDER BY at_ms DESC LIMIT 1",
        [until],|r|Ok((r.get::<_,Id>(0)?,r.get::<_,String>(1)?))
    ) else {println!("No scoped history");return;};
    let points=db.prepare(
        "SELECT at_ms,used,reset_ms FROM quota_observations WHERE minutes=10080 AND account=?1 AND plan=?2 AND conflict=0 AND reset_ms>at_ms AND at_ms<=?3 ORDER BY at_ms")
        .unwrap().query_map(params![id,plan,until],|r| Ok((r.get::<_,i64>(0)?,r.get::<_,f64>(1)?,r.get::<_,i64>(2)?)))
        .unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap();
    let mut calc = Calculator::default();
    let mut times = Vec::new();
    let mut changes = Vec::new();
    let mut widths = Vec::new();
    let mut reasons = BTreeMap::new();
    let (
        mut trials,
        mut a_count,
        mut enough,
        mut fixed,
        mut matched,
        mut recent,
        mut recent_n,
        mut neutral,
    ) = (0, 0, 0, 0, 0, 0, 0, 0);
    let mut last = None;
    let mut deadline = 0i64;
    let mut high = -1.;
    let mut latest = Snapshot::default();
    for (at, used, reset) in points {
        if deadline.abs_diff(reset) > 120000 {
            deadline = reset;
            high = -1.;
            last = None;
        }
        if used <= high {
            continue;
        }
        high = used;
        let start = Instant::now();
        let samples = calc.samples(db, id, &plan, at, true, days).unwrap();
        if !samples.first().is_some_and(|s| s.range.end.at == at) {
            continue;
        }
        let (out, _) = compare(&samples, true, true);
        latest = out;
        times.push(start.elapsed().as_micros() as f64 / 1000.);
        if out.measured.is_some() {
            a_count += 1;
        }
        if out.pt < TARGET {
            last = None;
            continue;
        }
        trials += 1;
        if out.references < MIN_SIMILAR {
            last = None;
            continue;
        }
        enough += 1;
        let in_week = at >= until - 7 * DAY;
        if in_week {
            recent_n += 1;
        }
        *reasons.entry(format!("{:?}", out.hold)).or_insert(0usize) += 1;
        if let Some(b) = out.adjusted {
            if !out.shifted {
                fixed += 1;
            }
            matched += 1;
            if in_week {
                recent += 1;
            }
            if b.low <= 100. && b.high >= 100. {
                neutral += 1;
            }
            widths.push(b.high - b.low);
            if let Some((level, value)) = last {
                let difference: f64 = b.value - value;
                if used - level == 1. {
                    changes.push(difference.abs());
                }
            }
            last = Some((used, b.value));
        } else {
            last = None;
        }
    }
    fn percentile(v: &mut [f64], p: f64) -> Option<f64> {
        v.sort_by(f64::total_cmp);
        v.get(((v.len().saturating_sub(1)) as f64 * p).round() as usize)
            .copied()
    }
    println!("comparison {days}d; highs {}; A {a_count}; 10pt {trials}; 3+ references {enough}; fixed {fixed}; final {matched}; last 7d {recent}/{recent_n}; covers 100 {neutral}; holds {reasons:?}",times.len());
    println!("consecutive 1pt pairs {} absolute change p50 {:?} p95 {:?}; median B rounding span {:?}; compute ms p50 {:?} p95 {:?}; latest {:.1}pt A {} B {:?} matches {}",
        changes.len(),percentile(&mut changes,0.5),percentile(&mut changes,0.95),percentile(&mut widths,0.5),
        percentile(&mut times,0.5),percentile(&mut times,0.95),latest.pt,latest.measured.is_some(),latest.hold,latest.matched);
}

#[test]
fn last_success_is_scoped_and_does_not_override_hold() {
    let (_dir, mut store) = example();
    let mut calc = Calculator::default();
    let old = calc
        .calculate(&mut store.db, ACCOUNT, "plus", END, true, DAYS)
        .unwrap();
    point(&mut store.db, END + 1000, 60.);
    output(&mut store.db, END + 1000, 90, Some("different"), 1000);
    let new = calc
        .calculate(&mut store.db, ACCOUNT, "plus", END + 1000, true, DAYS)
        .unwrap();
    assert_eq!(new.hold, Hold::FewMatches);
    assert!(new.adjusted.is_none());
    assert_eq!(new.min_mix, Some(1.));
    assert_eq!(new.rejected_mix, 5);
    assert_eq!(new.last_match, Some((END, old.adjusted.unwrap(), false)));
    let switched = calc
        .calculate(&mut store.db, ACCOUNT, "plus", END + 1000, true, 7)
        .unwrap();
    assert!(switched.last_match.is_none());
}

#[test]
fn late_data_and_recovery_invalidate_previous_success() {
    for case in 0..3 {
        let (_dir, mut store) = example();
        let mut calc = Calculator::default();
        assert!(calc
            .calculate(&mut store.db, ACCOUNT, "plus", END, true, DAYS)
            .unwrap()
            .adjusted
            .is_some());
        match case {
            0 => output(&mut store.db, END - 10, 98, Some("gpt-5.2"), 1000),
            1 => {
                let tx = store.db.transaction().unwrap();
                store::gap(&tx, END - 10, END - 10, ACCOUNT, "Conflict", 1).unwrap();
                tx.commit().unwrap();
            }
            _ => point(&mut store.db, END + 500, 40.),
        }
        point(&mut store.db, END + 1000, if case == 2 { 50. } else { 60. });
        output(&mut store.db, END + 1000, 99, Some("different"), 1000);
        let new = calc
            .calculate(&mut store.db, ACCOUNT, "plus", END + 1000, true, DAYS)
            .unwrap();
        assert_eq!(new.hold, Hold::FewMatches);
        assert!(new.last_match.is_none());
    }
}
