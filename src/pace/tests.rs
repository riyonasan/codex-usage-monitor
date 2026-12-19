use super::*;
use crate::models::UsageData;
use Level::*;

const NOW: i64 = 2_000_000_000;
const POLL: u32 = 900_000;

fn points(reset: i64, observations: &[(i64, f64)]) -> Vec<Sample> {
    observations
        .iter()
        .map(|&(offset, used)| Sample {
            timestamp: NOW + offset,
            used,
            reset: NOW + reset,
        })
        .collect()
}

fn section(used: f64, deadline: i64) -> UsageSection {
    UsageSection::new(Some(used), time(NOW + deadline))
}

fn usage(offset: i64, used: f64, reset: i64) -> UsageData {
    UsageData {
        observed_at: time(NOW + offset).unwrap(),
        session: section(used, reset),
        weekly: UsageSection::default(),
        retry_error: None,
        codex_account: None,
        codex_plan: None,
        codex_window_seconds: [None; 2],
    }
}

fn close(actual: Option<f64>, expected: f64) {
    assert!(
        (actual.unwrap() - expected).abs() < EPSILON,
        "{actual:?} vs {expected}"
    );
}

#[test]
fn five_hour_distinguishes_idle_and_burst_at_identical_remaining_quota() {
    for step in [1, 5, 15] {
        for (start, expected, rate) in [(50.0, Surplus, 0.0), (0.0, Warning, 140.0)] {
            let mut history = History::default();
            let mut snapshot = Snapshot::default();
            for minute in (-60..=0).step_by(step) {
                let mut data = usage(
                    minute * MINUTE,
                    if minute < 0 { start } else { 50.0 },
                    2 * HOUR,
                );
                (snapshot, _, _) = history.observe(&mut data);
            }
            let a = snapshot.session;
            assert_eq!(a.section.remaining(), Some(50.0));
            assert_eq!(a.level, expected);
            close(a.budget, 25.0);
            close(a.forecast, rate);
            if rate == 0.0 {
                assert_eq!(a.outcome, Some(Outcome::Left(50.0)));
            } else {
                assert_eq!(a.outcome, Some(Outcome::RunsOut(time(NOW + 1286).unwrap())));
            }
        }
    }
}

#[test]
fn irregular_samples_interpolate_only_inside_covered_intervals() {
    let samples = points(
        2 * HOUR,
        &[
            (-3900, 6.0),
            (-3200, 13.0),
            (-2200, 23.0),
            (-1100, 34.0),
            (0, 45.0),
        ],
    );
    let a = assess(Window::Session, &samples, false);
    assert_eq!(a.basis, Basis::Blended);
    close(a.forecast, 36.0);
    let hourly = points(HOUR, &[(-HOUR, 10.0), (0, 20.0)]);
    let estimate = session_rate(&hourly, NOW);
    assert_eq!(
        (estimate.forecast, estimate.basis),
        (Some(10.0), Basis::Hour)
    );
    let quarter = points(HOUR, &[(-900, 20.0), (0, 20.0)]);
    let q = assess(Window::Session, &quarter, false);
    assert_eq!((q.level, q.basis), (Normal, Basis::QuarterHour));
    let gap = points(HOUR, &[(-4 * HOUR, 10.0), (0, 20.0)]);
    let a = assess(Window::Session, &gap, false);
    assert_eq!(
        (a.level, a.basis, a.forecast),
        (Normal, Basis::Provisional, None)
    );
    for seconds in [20 * MINUTE, 65 * MINUTE] {
        for extra in [0, 1] {
            let s = points(HOUR, &[(-seconds - extra, 0.0), (0, 1.0)]);
            assert_eq!(session_rate(&s, NOW).forecast.is_some(), extra == 0);
        }
    }
}

#[test]
fn age_can_only_suspend_a_frozen_forecast_until_the_next_observation() {
    let mut h = History::default();
    let mut data = usage(0, 90.0, 45 * MINUTE);
    let (s, ..) = h.observe(&mut data);
    assert_eq!(s.session.level, Warning);
    assert_eq!(
        s.at(time(NOW + 15 * MINUTE).unwrap(), POLL).session,
        s.session
    );
    assert_eq!(
        s.at(time(NOW + 30 * MINUTE).unwrap(), POLL).session.basis,
        Basis::Stale
    );
    assert_eq!(
        s.at(time(NOW + 45 * MINUTE).unwrap(), POLL).session.basis,
        Basis::Expired
    );
    assert_eq!(
        s.at(time(NOW - 1).unwrap(), POLL).session.basis,
        Basis::ClockReversed
    );
    assert_eq!(
        s.until_stale(time(NOW).unwrap(), POLL),
        Some(Duration::from_secs(1800))
    );
}

#[test]
fn boundaries_do_not_invert_equalities_or_latch_unreliable_blue() {
    for (window, red) in [(Window::Session, 13.0), (Window::Weekly, 12.5)] {
        for (rate, expected) in [
            (10.0, Normal),
            (10.01, Caution),
            (red, Caution),
            (red + 0.01, Warning),
        ] {
            assert_eq!(classify(window, rate, 10.0, 0.0, true, false), expected);
        }
        for (surplus, blue, expected) in [
            (20.0, false, Surplus),
            (19.99, false, Normal),
            (15.0, true, Surplus),
            (14.99, true, Normal),
        ] {
            assert_eq!(classify(window, 5.0, 10.0, surplus, true, blue), expected);
        }
        assert_eq!(classify(window, 0.0, 10.0, 50.0, false, true), Normal);
        assert_eq!(classify(window, 15.0, 10.0, -10.0, true, true), Warning);
    }
    assert_eq!(provisional(40.0, 2 * HOUR), Normal);
    assert_eq!(provisional(30.0, 2 * HOUR), Caution);
    assert_eq!(provisional(29.99, 2 * HOUR), Warning);
}

// Build hourly observations; the supplied daily totals run oldest to newest.
fn days(daily: &[f64], remaining: f64, until_reset: i64) -> Vec<Sample> {
    let mut used = 100.0 - remaining - daily.iter().sum::<f64>();
    let mut timestamp = NOW - daily.len() as i64 * DAY;
    let reset = NOW + until_reset;
    let mut samples = vec![Sample {
        timestamp,
        used,
        reset,
    }];
    for day in daily {
        for hour in 1..=24 {
            timestamp += HOUR;
            samples.push(Sample {
                timestamp,
                used: used + *day * hour as f64 / 24.0,
                reset,
            });
        }
        used += day;
    }
    samples
}

#[test]
fn weekly_normalizes_available_days_and_skips_gaps_without_inventing_idle_time() {
    let mut samples = days(&[10.0, 40.0, 6.0], 35.0, 3 * DAY);
    samples.retain(|s| s.timestamp <= NOW - 2 * DAY || s.timestamp >= NOW - DAY);
    // No interior observations on the middle day, but both counters are known.
    close(weekly_rate(&samples, NOW).forecast, 17.0);
    close(
        weekly_rate(&days(&[10.0, 6.0], 35.0, 3 * DAY), NOW).forecast,
        7.5,
    );
    close(weekly_rate(&days(&[0.0], 35.0, 3 * DAY), NOW).forecast, 0.0);
    let offline = points(3 * DAY, &[(-3 * DAY, 10.0), (-DAY, 20.0), (0, 30.0)]);
    close(weekly_rate(&offline, NOW).forecast, 10.);
    let missing_boundary = points(
        3 * DAY,
        &[
            (-3 * DAY, 10.),
            (-DAY - 4 * HOUR, 18.),
            (-DAY + 4 * HOUR, 22.),
            (0, 30.),
        ],
    );
    let a = assess(Window::Weekly, &missing_boundary, false);
    assert_eq!((a.level, a.basis, a.forecast), (Pending, Basis::Gap, None));
    close(a.average.map(|(value, _)| value), 20.0 / 3.0);
    let short = points(3 * DAY, &[(-DAY + 1, 10.0), (0, 30.0)]);
    assert_eq!(weekly_rate(&short, NOW).basis, Basis::FirstDay);
}

#[test]
fn daily_consumption_survives_sleep_but_not_uncertain_boundaries() {
    // 09:00, 23:00, next 08:00, next 09:00.
    let samples = points(
        3 * DAY,
        &[(-DAY, 20.), (-10 * HOUR, 30.), (-HOUR, 35.), (0, 37.)],
    );
    close(weekly_rate(&samples, NOW).forecast, 17.);
    for (extra, valid) in [(0, true), (1, false)] {
        let samples = points(
            3 * DAY,
            &[(-DAY - HOUR, 20.), (-DAY + HOUR + extra, 22.), (0, 25.)],
        );
        let a = assess(Window::Weekly, &samples, true);
        if valid {
            close(a.forecast, 4.);
            assert_eq!(a.level, Surplus);
        } else {
            assert_eq!((a.level, a.basis, a.forecast), (Pending, Basis::Gap, None));
        }
    }
    // A long gap spanning the older day's end must not be interpolated either.
    let gap = points(
        3 * DAY,
        &[(-2 * DAY, 10.), (-DAY - 3 * HOUR, 15.), (0, 30.)],
    );
    assert_eq!(daily_consumption(&gap, NOW - DAY), None);
    assert_eq!(weekly_boundary(&gap, NOW + 1), None);
    assert_eq!(weekly_boundary(&gap, NOW - 2 * DAY - 1), None);
}

#[test]
fn compare_synthetic_patterns_seven_days_with_nightly_sleep() {
    let mut history = History::default();
    let mut samples = Vec::new();
    let (mut old, mut new) = (0, 0);
    // 16 h online at the default 15-minute interval, then 8 h asleep.
    for day in 0..7 {
        for tick in 0..64 {
            let offset = day * DAY + tick * 15 * MINUTE;
            let used = day as f64 * 8. + tick as f64 / 8.;
            let mut data = UsageData {
                observed_at: time(NOW + offset).unwrap(),
                weekly: section(used, 7 * DAY),
                ..UsageData::default()
            };
            let a = history.observe(&mut data).0.weekly;
            samples.push(Sample {
                timestamp: NOW + offset,
                used,
                reset: NOW + 7 * DAY,
            });
            if day == 0 {
                assert_eq!(a.forecast, None);
                continue;
            }
            let end = NOW + offset;
            old += usize::from(consumption(&samples, end - DAY, end, 2 * HOUR).is_some());
            new += usize::from(a.forecast.is_some());
            close(a.forecast, 8.);
            assert_eq!(a.level, Surplus);
        }
    }
    println!("7d nightly sleep: usable daily forecasts after day one {old}/384 -> {new}/384");
    assert_eq!((old, new), (0, 384));
}

#[test]
fn a_reset_during_sleep_starts_new_weekly_history_before_subtraction() {
    for (before, after, old_reset, new_reset) in
        [(30., 32., -4 * HOUR, 6 * DAY), (55., 2., 3 * DAY, 3 * DAY)]
    {
        let mut history = History::default();
        for (offset, used, reset) in [
            (-DAY, 20., old_reset),
            (-9 * HOUR, before, old_reset),
            (0, after, new_reset),
        ] {
            let mut data = UsageData {
                observed_at: time(NOW + offset).unwrap(),
                weekly: section(used, reset),
                ..UsageData::default()
            };
            let a = history.observe(&mut data).0.weekly;
            if offset == 0 {
                assert_eq!(
                    (a.basis, a.level, a.forecast, a.average),
                    (Basis::FirstDay, Pending, None, None)
                );
                assert_eq!(a.section.percentage, Some(after));
            }
        }
    }
}

#[test]
fn both_buckets_prioritize_exhaustion_over_history_but_never_past_reset() {
    let mut history = History::default();
    for at in [-HOUR, 0] {
        let mut data = usage(at, 100.0, 3600);
        data.weekly = section(100.0, 3600);
        let (s, ..) = history.observe(&mut data);
        for assessment in [s.session, s.weekly] {
            assert_eq!(
                (assessment.level, assessment.basis),
                (Warning, Basis::Exhausted)
            );
            assert_eq!(
                assessment
                    .at(time(NOW + HOUR).unwrap(), Duration::MAX)
                    .level,
                Pending
            );
        }
    }
    let mut data = usage(60, 100.0, 3600);
    data.session.resets_at = None;
    let (s, bytes, ..) = history.observe(&mut data);
    assert!(bytes.is_none());
    assert_eq!(s.session.basis, Basis::UnknownReset);
    assert_eq!(s.session.section.remaining(), Some(0.0));
    assert_eq!(s.weekly.basis, Basis::Missing);
    let mut expired = usage(HOUR, 100.0, HOUR);
    assert_eq!(
        history.observe(&mut expired).0.session.basis,
        Basis::Expired
    );
}

#[test]
fn repeated_samples_cannot_release_a_warning_and_a_new_cycle_does_not_inherit_it() {
    let mut h = History::default();
    let mut first = usage(-1800, 90.0, HOUR);
    assert_eq!(h.observe(&mut first).0.session.level, Warning);
    let mut next = usage(-900, 90.0, HOUR);
    let (snapshot, bytes, ..) = h.observe(&mut next);
    assert_eq!(snapshot.session.level, Warning);
    assert!(snapshot.session.easing);
    let mut restarted = History::decode(&bytes.unwrap(), time(NOW).unwrap()).unwrap();
    for offset in [-900, -1000] {
        let mut repeated = usage(offset, 99.0, HOUR);
        let (s, bytes, ..) = restarted.observe(&mut repeated);
        assert!(bytes.is_none());
        assert_eq!(s.session, snapshot.session);
        assert_eq!(repeated.session.percentage, Some(90.0));
    }
    let mut last = usage(0, 90.0, HOUR);
    assert_eq!(restarted.observe(&mut last).0.session.level, Normal);
    let mut reset = usage(0, 0.0, 5 * HOUR);
    assert_eq!(h.observe(&mut reset).0.session.level, Normal);
}

#[test]
fn old_weekly_rows_migrate_independently_of_missing_session_and_survive_restart() {
    let mut rows = days(&[8.0], 64.0, 3 * DAY);
    rows.pop();
    rows.reverse();
    let mut legacy = serde_json::json!({"samples":rows});
    let items = legacy["samples"].as_array_mut().unwrap();
    items.push(serde_json::json!({"timestamp":NOW-100,"used":0.0,"reset":null}));
    items.push(serde_json::json!({"timestamp":NOW-50,"used":110.0,"reset":NOW+3*DAY}));
    let mut h = History::decode(legacy.to_string().as_bytes(), time(NOW).unwrap()).unwrap();
    let mut data = usage(0, 25.0, 2 * HOUR);
    data.weekly = section(36.0, 3 * DAY);
    let (s, bytes, ..) = h.observe(&mut data);
    close(s.weekly.forecast, 8.0);
    assert_eq!(s.weekly.level, Surplus);
    let bytes = bytes.unwrap();
    let stored: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(stored["samples"].as_array().unwrap().len(), 25);
    assert_eq!(stored["session"]["samples"].as_array().unwrap().len(), 1);
    let mut h = History::decode(&bytes, time(NOW + HOUR).unwrap()).unwrap();
    let mut no_session = usage(900, 0.0, 2 * HOUR);
    no_session.session = UsageSection::default();
    no_session.weekly = data.weekly;
    let (s, ..) = h.observe(&mut no_session);
    assert_eq!(s.session.basis, Basis::Missing);
    assert_eq!(s.weekly.level, Surplus);
    let mut no_week = usage(HOUR, 25.0, 2 * HOUR);
    let (s, ..) = h.observe(&mut no_week);
    assert_eq!(s.session.level, Surplus);
    assert_eq!(s.weekly.basis, Basis::Missing);
}

#[test]
fn compare_synthetic_patterns() {
    // Compare the same known observations with d2623de. This isolates the
    // forecast from warning hysteresis. The scenarios are not production logs.
    for (start, expected) in [(50.0, Surplus), (0.0, Warning)] {
        let samples = points(2 * HOUR, &[(-HOUR, start), (-900, start), (0, 50.0)]);
        let result = assess(Window::Session, &samples, false);
        let old = provisional(50.0, 2 * HOUR);
        println!(
            "5h start {start} -> 50  old {old:?}  new {:?} {:?} {:?}",
            result.level, result.forecast, result.outcome
        );
        assert_eq!((old, result.level), (Normal, expected));
    }
    for (pattern, remaining, until, rate, expected) in [
        ([0., 0., 24.], 30., 3 * DAY, 12., Caution),
        ([24., 0., 0.], 30., 3 * DAY, 4.8, Normal),
        ([8., 8., 8.], 30., 3 * DAY, 8., Normal),
        ([8., 12., 12.], 64., 3 * DAY + DAY / 2, 11.2, Surplus),
        ([0., 24., 0.], 55., 3 * DAY, 7.2, Normal),
    ] {
        let result = assess(Window::Weekly, &days(&pattern, remaining, until), false);
        let old_rate = pattern.iter().sum::<f64>() / 3.0;
        let old = classify(
            Window::Weekly,
            old_rate,
            result.budget.unwrap(),
            0.,
            false,
            false,
        );
        println!(
            "7d {pattern:?}  old {old_rate:.2} {old:?}  new {:.2} {:?} {:?}",
            result.forecast.unwrap(),
            result.level,
            result.outcome
        );
        close(result.forecast, rate);
        assert_eq!((old, result.level), (Normal, expected));
        if expected == Surplus {
            let Some(Outcome::Left(v)) = result.outcome else {
                panic!("missing surplus")
            };
            close(Some(v), 24.8);
        }
    }

    // A steady hour, a lasting change, and an isolated burst/pause can have
    // exactly the same past. Report sensitivity to what happens next.
    for scenario in ["continues", "reverts", "steady"] {
        let (mut count, mut old_correct, mut new_correct, mut blues, mut true_blues) =
            (0, 0, 0, 0, 0);
        let (mut initial_blue, mut initial_risk, mut guarded_risk) = (0, 0, 0);
        for prev in [0., 4., 12., 24., 36., 48.] {
            for recent in [0., 4., 12., 24., 36., 48.] {
                if (scenario == "steady") != (prev == recent) {
                    continue;
                }
                for remaining in [10., 20., 30., 40., 50.] {
                    let used = 100. - remaining;
                    let samples = points(
                        2 * HOUR,
                        &[
                            (-HOUR, used - 0.75 * prev - 0.25 * recent),
                            (-900, used - 0.25 * recent),
                            (0, used),
                        ],
                    );
                    let next = if scenario == "reverts" { prev } else { recent };
                    let actual_risk = next * 2. > remaining;
                    let result = assess(Window::Session, &samples, false);
                    count += 1;
                    old_correct +=
                        i32::from((provisional(remaining, 2 * HOUR) >= Caution) == actual_risk);
                    new_correct += i32::from((result.level >= Caution) == actual_risk);
                    if remaining - 2. * result.forecast.unwrap() + EPSILON >= 20. {
                        initial_blue += 1;
                        initial_risk += i32::from(actual_risk);
                    }
                    if result.level == Surplus {
                        guarded_risk += i32::from(actual_risk);
                        blues += 1;
                        true_blues += i32::from(remaining - next * 2. >= 20.);
                    }
                }
            }
        }
        println!("5h {scenario} risk correct old {old_correct}/{count} new {new_correct}/{count}, surplus >=20 confirmed {true_blues}/{blues}");
        println!("5h {scenario} depleted among blue: proposal {initial_risk}/{initial_blue}, guarded {guarded_risk}/{blues}");
        assert_eq!(guarded_risk, 0);
        if scenario == "steady" {
            assert_eq!(new_correct, count);
        }
    }
}

// A hypothetical next pace is drawn from *each* observed period in turn.
// Compare the proposal and actual colors on identical, feasible histories.
struct BlueGrid<const N: usize> {
    cases: usize,
    proposed: usize,
    guarded: usize,
    proposed_empty: [usize; N],
    guarded_empty: [usize; N],
}

impl<const N: usize> BlueGrid<N> {
    fn new() -> Self {
        Self {
            cases: 0,
            proposed: 0,
            guarded: 0,
            proposed_empty: [0; N],
            guarded_empty: [0; N],
        }
    }

    fn record(&mut self, result: Assessment, remaining: f64, time_left: f64, rates: [f64; N]) {
        self.cases += 1;
        let proposed = remaining - time_left * result.forecast.unwrap() + EPSILON >= 20.;
        let guarded = result.level == Surplus;
        self.proposed += usize::from(proposed);
        self.guarded += usize::from(guarded);
        for (i, rate) in rates.into_iter().enumerate() {
            if rate * time_left > remaining + EPSILON {
                self.proposed_empty[i] += usize::from(proposed);
                self.guarded_empty[i] += usize::from(guarded);
            }
        }
    }

    fn check(self, expected: (usize, usize, usize)) {
        println!(
            "{} cases, depleted among blue (newest first): proposal {:?}/{}, guarded {:?}/{}",
            self.cases, self.proposed_empty, self.proposed, self.guarded_empty, self.guarded
        );
        assert_eq!((self.cases, self.proposed, self.guarded), expected);
        assert_eq!(self.guarded_empty, [0; N]);
    }
}

#[test]
fn compare_synthetic_patterns_blue_across_session_lengths() {
    let mut grid = BlueGrid::<2>::new();
    let rates = [0., 4., 12., 24., 36., 48.];
    for prev in rates {
        for recent in rates {
            for remaining in (10..=90).step_by(5) {
                let remaining = remaining as f64;
                let used = 100. - remaining;
                let first = used - 0.75 * prev - 0.25 * recent;
                if first < 0. {
                    continue;
                }
                for half_hours in 1..=8 {
                    let samples = points(
                        half_hours * HOUR / 2,
                        &[(-HOUR, first), (-900, used - 0.25 * recent), (0, used)],
                    );
                    let result = assess(Window::Session, &samples, false);
                    grid.record(result, remaining, half_hours as f64 / 2., [recent, prev]);
                }
            }
        }
    }
    grid.check((4120, 1558, 1342));
}

#[test]
fn compare_synthetic_patterns_independent_weekly_days() {
    let mut grid = BlueGrid::<3>::new();
    let mut errors = [[0.; 2]; 3];
    let rates = [0., 4., 8., 16., 24.];
    for a in rates {
        for b in rates {
            for c in rates {
                for rem in [20., 30., 40., 50., 60., 70., 80.] {
                    if a + b + c + rem > 100. {
                        continue;
                    }
                    let result = assess(Window::Weekly, &days(&[a, b, c], rem, 3 * DAY), false);
                    grid.record(result, rem, 3., [c, b, a]);
                    for (error, future) in errors.iter_mut().zip([c, b, a]) {
                        error[0] += ((a + b + c) / 3. - future).abs();
                        error[1] += (result.forecast.unwrap() - future).abs();
                    }
                }
            }
        }
    }
    for (i, [old, new]) in errors.into_iter().enumerate() {
        println!(
            "7d repeat day -{} MAE old {:.2} new {:.2} pt/day",
            i + 1,
            old / grid.cases as f64,
            new / grid.cases as f64
        );
    }
    assert!(errors[0][1] < errors[0][0]);
    grid.check((673, 291, 216));
}

#[test]
fn localized_details_cover_both_windows_and_date_crossings_without_infinite_estimates() {
    use crate::localization::LanguageId;
    let snapshot = Snapshot {
        session: assess(
            Window::Session,
            &points(2 * HOUR, &[(-HOUR, 0.), (-900, 0.), (0, 50.)]),
            false,
        ),
        weekly: assess(Window::Weekly, &days(&[0., 0., 0.], 64., 3 * DAY), false),
    };
    for language in LanguageId::ALL {
        let strings = language.strings();
        let t = strings.pace;
        let text = snapshot.details(strings, time(NOW).unwrap(), |at| {
            at.map(|v| {
                if seconds(v).unwrap() > NOW {
                    "2033-05-19 00:11".into()
                } else {
                    "2033-05-18 23:50".into()
                }
            })
        });
        for label in [
            strings.session_window,
            strings.weekly_window,
            t.budget,
            t.forecast,
            t.updated,
            t.left,
            t.runs_out,
            t.surplus,
            t.warning,
            "140.0",
            "0.0",
            "2033-05-19 00:11",
            "2033-05-18 23:50",
        ] {
            assert!(text.contains(label), "{language:?} {label} {text}");
        }
        assert!(!text.contains("NaN"));
        assert!(!text.contains("∞"));
    }
}

#[test]
fn short_weekly_averages_remain_informational_and_never_change_the_color() {
    for elapsed in [HOUR - 1, HOUR, DAY - 1] {
        let a = assess(
            Window::Weekly,
            &points(3 * DAY, &[(-elapsed, 20.), (0, 22.)]),
            false,
        );
        assert_eq!(
            (a.level, a.basis, a.forecast, a.outcome),
            (Pending, Basis::FirstDay, None, None)
        );
        if elapsed >= HOUR {
            let (rate, span) = a.average.unwrap();
            close(Some(rate), 2. * DAY as f64 / elapsed as f64);
            assert_eq!(span.as_secs(), elapsed as u64);
        } else {
            assert!(a.average.is_none());
        }
    }
}

#[test]
fn blue_needs_fast_pace_margin_and_retains_exactly_fifteen_points() {
    let samples = points(2 * HOUR, &[(-HOUR, 42.), (-900, 60.), (0, 60.)]);
    let pause = assess(Window::Session, &samples, false);
    assert_eq!((pause.level, pause.basis), (Normal, Basis::Variable));
    close(pause.forecast, 7.2);
    // Exactly 15 left at reset with zero recent consumption.
    let stable = points(HOUR, &[(-HOUR, 85.), (-900, 85.), (0, 85.)]);
    assert_eq!(assess(Window::Session, &stable, true).level, Surplus);
    assert_eq!(assess(Window::Session, &stable, false).level, Normal);
    let week = assess(Window::Weekly, &days(&[0., 0., 16.], 45., 3 * DAY), false);
    assert_eq!((week.level, week.basis), (Normal, Basis::Variable));
    let bounce = points(3 * HOUR, &[(-HOUR, 12.), (-900, 30.), (0, 30.)]);
    assert_eq!(
        assess(Window::Session, &bounce, false).basis,
        Basis::Variable
    );
    // An earlier heavy day may return. At exactly the budget it still lasts.
    let at_budget = assess(Window::Weekly, &days(&[0., 18., 0.], 54., 3 * DAY), false);
    assert_eq!(at_budget.level, Surplus);
    let over = assess(Window::Weekly, &days(&[0., 18.1, 0.], 54., 3 * DAY), true);
    assert_eq!((over.level, over.basis), (Normal, Basis::Variable));
    let boundary = assess(Window::Weekly, &days(&[0., 0., 10.], 45., 3 * DAY), false);
    assert_eq!(boundary.level, Surplus);
}

#[test]
fn reset_jitter_after_expiry_cannot_erase_the_last_accepted_observation() {
    let mut h = History::default();
    let (initial, bytes, ..) = h.observe(&mut usage(-2700, 90., 0));
    assert_eq!(initial.session.level, Warning);
    let at = time(NOW + 10).unwrap();
    let mut h = History::decode(&bytes.unwrap(), at).unwrap();
    let (late, bytes, ..) = h.observe(&mut usage(10, 90., 80));
    assert!(bytes.is_none());
    assert_eq!(late.session.basis, Basis::Expired);
    assert_eq!(late.at(at, POLL).session.section.remaining(), None);
    assert_eq!(
        h.observe(&mut usage(-2700, 90., 0)).0.session.level,
        Warning
    );
    let (next, ..) = h.observe(&mut usage(20, 0., 5 * HOUR));
    assert_eq!(
        (next.session.level, next.session.basis),
        (Normal, Basis::Provisional)
    );
}

#[test]
fn weekly_accounts_with_different_deadlines_do_not_share_history_after_restart() {
    use crate::models::CodexAccount;
    let a = CodexAccount::from_id(Some("example-account-a"));
    let b = CodexAccount::from_id(Some("example-account-b"));
    let mut history = History::default();
    let data = |at, owner, used, reset| UsageData {
        codex_account: owner,
        observed_at: time(NOW + at).unwrap(),
        weekly: section(used, reset),
        ..UsageData::default()
    };
    let mut first = data(-DAY, a, 12., 5 * DAY);
    first.session = section(100., -DAY + HOUR);
    let (_, saved, _) = history.observe(&mut first);
    let saved = saved.unwrap();
    assert!(!String::from_utf8_lossy(&saved).contains("example-account-a"));

    let mut same = History::decode(&saved, time(NOW).unwrap()).unwrap();
    let (snapshot, bytes, changes) = same.observe(&mut data(0, a, 20., 5 * DAY));
    assert!(!changes.account);
    close(snapshot.weekly.forecast, 8.);
    let mut history = History::decode(&bytes.unwrap(), time(NOW + 60).unwrap()).unwrap();
    let mut switched = data(60, b, 85., 3 * DAY);
    let (snapshot, bytes, changes) = history.observe(&mut switched);
    assert!(changes.account && changes.session && changes.weekly);
    assert_eq!(switched.weekly.remaining(), Some(15.));
    assert_eq!(snapshot.weekly.section, switched.weekly);
    assert_eq!(
        (snapshot.weekly.basis, snapshot.weekly.level),
        (Basis::FirstDay, Pending)
    );
    assert_eq!(snapshot.weekly.forecast, None);
    assert_eq!(snapshot.session.basis, Basis::Missing);
    let saved: serde_json::Value = serde_json::from_slice(&bytes.unwrap()).unwrap();
    assert_eq!(saved["samples"].as_array().unwrap().len(), 1);
    assert_eq!(saved["session"]["samples"].as_array().unwrap().len(), 0);
    assert!(!saved.to_string().contains("example-account-b"));
}

#[test]
fn a_legacy_history_binds_only_compatible_deadlines_and_never_stores_a_raw_id() {
    let legacy = serde_json::json!({"samples": points(5 * DAY, &[(-DAY, 10.), (-HOUR, 20.)])});
    for (reset, used, expected, changed) in
        [(5 * DAY, 21., Some(11.), false), (3 * DAY, 85., None, true)]
    {
        let mut h =
            History::decode(&serde_json::to_vec(&legacy).unwrap(), time(NOW).unwrap()).unwrap();
        let mut data = UsageData {
            weekly: section(used, reset),
            codex_account: crate::models::CodexAccount::from_id(Some("legacy-account")),
            observed_at: time(NOW).unwrap(),
            ..UsageData::default()
        };
        let (s, bytes, cycles) = h.observe(&mut data);
        assert_eq!(cycles.account, changed);
        assert_eq!(s.weekly.section.percentage, Some(used));
        assert_eq!(s.weekly.forecast, expected);
        assert!(!String::from_utf8_lossy(&bytes.unwrap()).contains("legacy-account"));
    }
}

#[test]
fn same_deadline_drop_retires_only_the_affected_cycle() {
    let mut history = History::default();
    let mut first = usage(-900, 90., HOUR);
    first.weekly = section(20., 3 * DAY);
    history.observe(&mut first);
    let mut next = usage(0, 5., HOUR);
    next.weekly = section(21., 3 * DAY);
    let (_, _, cycles) = history.observe(&mut next);
    assert!(!cycles.account && cycles.session && !cycles.weekly);
}

#[test]
fn resolving_a_new_cycles_missing_deadline_keeps_its_pending_alert_keys() {
    let mut h = History::default();
    h.observe(&mut usage(-HOUR, 95., -30));
    let mut unknown = usage(0, 82., HOUR);
    unknown.session.resets_at = None;
    assert!(!h.observe(&mut unknown).2.session);
    let (snapshot, _, changes) = h.observe(&mut usage(60, 83., HOUR));
    assert!(!changes.session);
    assert_eq!(snapshot.session.forecast, None);
}
