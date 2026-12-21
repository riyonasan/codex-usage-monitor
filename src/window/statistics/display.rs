//! Pure layout choices and presentation. All SQL and comparisons run in the worker.
use super::*;

pub(in crate::window) fn normalize_windows(
    session: &mut bool,
    weekly: &mut bool,
    only_codex: bool,
    show: bool,
) {
    if !*session && !*weekly && !(only_codex && show) {
        if show {
            *weekly = true;
        } else {
            *session = true;
        }
    }
}

fn change(session: &mut bool, weekly: &mut bool, show: &mut bool, only_codex: bool, id: u16) {
    let alone = only_codex && *show;
    match id {
        IDM_SHOW_SESSION_WINDOW if !*session || *weekly || alone => *session = !*session,
        IDM_SHOW_WEEKLY_WINDOW if !*weekly || *session || alone => *weekly = !*weekly,
        IDM_SHOW_EFFICIENCY => {
            *show = !*show;
            if !*show && !*weekly && !*session {
                *weekly = true;
            }
        }
        _ => {}
    }
    normalize_windows(session, weekly, only_codex, *show);
}

pub(in crate::window) fn toggle(hwnd: HWND, id: u16) {
    let (lang, o, enable) = {
        let state = lock_state();
        let Some(s) = state.as_ref() else { return };
        if id == IDM_SHOW_EFFICIENCY
            && (!s.show_codex || s.statistics.busy() || gdiplus_text_enabled())
        {
            return;
        }
        let o = s.statistics.options;
        (
            s.language,
            o,
            id == IDM_SHOW_EFFICIENCY && !o.show_efficiency && !o.enabled,
        )
    };
    if enable && !consent(hwnd, lang, o) {
        return;
    }
    {
        let mut state = lock_state();
        let Some(s) = state.as_mut() else { return };
        if s.statistics.options != o || (enable && s.statistics.busy()) {
            return;
        }
        if enable {
            s.statistics.options.enabled = true;
            s.statistics.launch(hwnd, None);
        }
        let only = s.show_codex && !s.show_claude_code && !s.show_antigravity;
        change(
            &mut s.show_session_window,
            &mut s.show_weekly_window,
            &mut s.statistics.options.show_efficiency,
            only,
            id,
        );
    }
    save_options(hwnd, lang, false);
    position_at_taskbar();
    render_layered();
    schedule_countdown_timer();
    sync_tray_icons(hwnd);
}

pub(in crate::window) fn extra_width(codex: bool, session: bool, weekly: bool, show: bool) -> i32 {
    if codex && session && weekly && show {
        sc(52)
    } else {
        0
    }
}

fn number(value: f64) -> String {
    let digits = format!("{value:.0}");
    let mut result = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            result.push(',');
        }
        result.push(c);
    }
    result
}

fn label(lang: LanguageId, reason: Hold) -> &'static str {
    let t = lang.stats();
    match reason {
        Hold::Ready => "",
        Hold::Waiting => t.waiting,
        Hold::Stale => t.stale,
        Hold::Measuring => t.measuring,
        Hold::Gap => t.gap,
        Hold::Unsynced => t.unsynced,
        Hold::External => t.external,
        Hold::Unobserved => t.unobserved,
        Hold::ZeroOutput => t.zero,
        Hold::Settings => t.settings,
        Hold::Charge => t.charge,
        Hold::Inputs => t.inputs,
        Hold::FewMatches => t.few,
        Hold::FewDays => t.few_dates,
        Hold::ZeroBaseline => t.no_base,
    }
}

fn point_count(pt: f64) -> String {
    if pt.fract() == 0. {
        format!("{pt:.0}")
    } else {
        format!("{pt:.1}")
    }
}

fn view(stats: &Statistics, lang: LanguageId, now: i64) -> (Snapshot, String) {
    let p = &stats.progress;
    if p.phase != Phase::Ready || !stats.options.enabled {
        return (Snapshot::default(), status(lang, p));
    }
    let mut snap = p.snapshot.at(now);
    if stats.options.coverage != Coverage::Unknown {
        snap = Snapshot {
            hold: if stats.options.coverage == Coverage::External {
                Hold::External
            } else {
                Hold::Unsynced
            },
            ..Snapshot::default()
        };
    }
    let mut reason = label(lang, snap.hold).to_owned();
    match snap.hold {
        Hold::Measuring => reason.push_str(&format!("  {} / {TARGET:.0} pt", point_count(snap.pt))),
        Hold::FewMatches => reason.push_str(&format!("  {} / {MIN_SIMILAR}", snap.matched)),
        Hold::FewDays => reason.push_str(&format!("  {} / {MIN_DATES}", snap.dates)),
        _ => {}
    }
    (snap, reason)
}

pub(in crate::window) struct Badge {
    pub(in crate::window) value: String,
    note: String,
}

pub(in crate::window) fn badge(s: &AppState) -> Option<Badge> {
    if !s.show_codex || !s.statistics.options.show_efficiency {
        return None;
    }
    let (snap, reason) = view(&s.statistics, s.language, usage_statistics::now());
    let value = match snap.adjusted {
        Some(b) => {
            let mark = if snap.provisional { "≈" } else { "" };
            if b.value >= 9999.5 {
                format!("{mark}10k+")
            } else {
                format!("{mark}{:.0}", b.value)
            }
        }
        None => "—".to_string(),
    };
    let note = if snap.adjusted.is_some() && snap.provisional {
        s.language.stats().provisional.to_string()
    } else {
        reason
    };
    Some(Badge { value, note })
}

fn local_time(millis: i64) -> String {
    u64::try_from(millis)
        .ok()
        .and_then(|ms| UNIX_EPOCH.checked_add(Duration::from_millis(ms)))
        .and_then(|at| format_precise_reset_time(Some(at)))
        .unwrap_or_else(|| "—".to_string())
}

fn describe(stats: &Statistics, lang: LanguageId, now: i64) -> String {
    let (snap, reason) = view(stats, lang, now);
    let t = lang.stats();
    let b = snap
        .adjusted
        .map_or_else(|| "—".to_string(), |v| number(v.value));
    let a = snap
        .measured
        .map_or_else(|| "—".to_string(), |v| number(v.value));
    let ratio = snap
        .overall
        .map_or_else(|| "—".to_string(), |v| number(v.value));
    let mut lines = vec![
        format!("{} B   {b}    ({})", t.adjusted, t.like),
        format!("{} A   {a} tok/pt    ({} {ratio})", t.measured, t.overall),
    ];
    if !reason.is_empty() {
        lines.push(reason);
    }
    if snap.end > 0 {
        lines.push(format!(
            "{} pt    {} – {}",
            point_count(snap.pt),
            local_time(snap.start),
            local_time(snap.end)
        ));
        let span = comparison_range(lang, stats.options.comparison_days);
        lines.push(format!("{span}   ·   {} {}", t.references, snap.references));
        if matches!(
            snap.hold,
            Hold::Ready | Hold::FewDays | Hold::FewMatches | Hold::ZeroBaseline
        ) {
            lines.push(format!(
                "{} {}   ·   {} {}",
                t.matches, snap.matched, t.dates, snap.dates
            ));
        }
        if matches!(snap.hold, Hold::FewMatches | Hold::FewDays) {
            let [last, minimum, mix, major, inputs, quality] = t.diagnostics;
            if let Some((end, rate, provisional)) = snap.last_match {
                let mark = if provisional { "≈" } else { "" };
                lines.push(format!(
                    "{last} B   {mark}{}  ({}–{})   {}",
                    number(rate.value),
                    number(rate.low),
                    number(rate.high),
                    local_time(end)
                ));
            }
            if snap.hold == Hold::FewMatches {
                let rejects = [
                    (mix, snap.rejected_mix),
                    (major, snap.rejected_major),
                    (inputs, snap.rejected_inputs),
                    (quality, snap.rejected_quality),
                ];
                if let Some(&(cause, count)) = rejects
                    .iter()
                    .filter(|(_, n)| *n > 0)
                    .max_by_key(|(_, n)| *n)
                {
                    lines.push(format!("{cause}  × {count}"));
                }
                if let Some(distance) = snap.min_mix {
                    lines.push(format!(
                        "{minimum}  {:.2}%   (≤ {:.0}%)",
                        100. * distance,
                        100. * usage_statistics::MIX_LIMIT
                    ));
                }
            }
        }
        if let Some(a) = snap.measured {
            let mut bounds = format!(
                "{}    A {}–{} tok/pt",
                t.rounding,
                number(a.low),
                number(a.high)
            );
            if let Some(b) = snap.adjusted {
                bounds.push_str(&format!("    B {}–{}", number(b.low), number(b.high)));
            }
            lines.push(bounds);
        }
        if snap.provisional && snap.measured.is_some() {
            let mut text = t.provisional.to_string();
            if snap.unclassified {
                text.push_str(&format!(" · {}", t.uncertain));
            }
            lines.push(text);
        }
        if snap.sparse {
            lines.push(t.sparse.into());
        }
    }
    lines.push(t.external_note.into());
    lines.join("\n")
}

pub(in crate::window) fn details(s: &AppState) -> Option<String> {
    let options = &s.statistics.options;
    if !s.show_codex || !(options.enabled || options.show_efficiency) {
        return None;
    }
    Some(describe(&s.statistics, s.language, usage_statistics::now()))
}

pub(in crate::window) fn paint_badge(
    hdc: HDC,
    width: i32,
    content_x: i32,
    row1: i32,
    row2: i32,
    single: i32,
    session: bool,
    weekly: bool,
    lang: LanguageId,
    badge: &Badge,
    color: Color,
) {
    let t = lang.stats();
    let draw = |text: &str, left: i32, top: i32, center: bool| unsafe {
        let _ = SetTextColor(hdc, COLORREF(color.to_colorref()));
        let mut line: Vec<u16> = text.encode_utf16().collect();
        let mut rect = RECT {
            left,
            top,
            right: width - sc(RIGHT_MARGIN),
            bottom: top + sc(SEGMENT_H),
        };
        let align = if center { DT_CENTER } else { DT_LEFT };
        DrawTextW(
            hdc,
            &mut line,
            &mut rect,
            align | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
    };
    if session && weekly {
        let x = width - sc(51);
        draw(t.column, x, row1, true);
        draw(&badge.value, x, row2, true);
    } else {
        let y = if session || weekly { row2 } else { single };
        draw(
            &format!("{}   {}     {}", t.short, badge.value, badge.note),
            content_x,
            y,
            false,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use usage_statistics::Rate;
    #[test]
    fn t15_restart_weekly_and_adjusted_shows_both_rates_in_details() {
        let raw = r#"{"show_session_window":false,"show_weekly_window":true,
                    "statistics":{"enabled":true,"show_efficiency":true}}"#;
        let loaded = normalize_settings(serde_json::from_str(raw).unwrap());
        let saved = serde_json::to_vec(&loaded).unwrap();
        let restored = normalize_settings(serde_json::from_slice(&saved).unwrap());
        assert!(
            !restored.show_session_window
                && restored.show_weekly_window
                && restored.statistics.show_efficiency
        );
        assert_eq!(extra_width(true, false, true, true), 0);
        let mut stats = Statistics::new(restored.statistics);
        stats.progress.phase = Phase::Ready;
        stats.progress.snapshot = Snapshot {
            start: 1767225600000,
            end: 1767229200000,
            expires: 1767236400000,
            pt: 10.,
            measured: Some(Rate {
                value: 30000.,
                low: 27272.7,
                high: 33333.3,
            }),
            overall: Some(Rate {
                value: 75.,
                ..Rate::default()
            }),
            adjusted: Some(Rate {
                value: 90.,
                low: 79.,
                high: 103.,
            }),
            matched: 3,
            dates: 2,
            references: 4,
            hold: Hold::Ready,
            ..Snapshot::default()
        };
        let at = stats.progress.snapshot.end;
        let detail = describe(&stats, LanguageId::Japanese, at);
        for needle in [
            "補正燃費 B   90",
            "実測燃費 A   30,000 tok/pt",
            "全体比 75",
            "類似区間 3",
            "全体の基準区間 4",
            "28日間",
            "他端末",
            "10 pt",
            "79–103",
        ] {
            assert!(detail.contains(needle), "{detail}");
        }
        stats.options.show_efficiency = false;
        assert_eq!(detail, describe(&stats, LanguageId::Japanese, at));
        for lang in LanguageId::ALL {
            let text = describe(&stats, lang, at);
            assert!(
                text.contains(" B   90") && text.contains(" A   30,000") && !text.contains("{n}")
            );
            assert!(text.contains(lang.stats().external_note));
            assert!(!lang.stats().notice.is_empty());
            for why in [
                Hold::Stale,
                Hold::Gap,
                Hold::Settings,
                Hold::Measuring,
                Hold::Waiting,
                Hold::Unsynced,
                Hold::External,
                Hold::Unobserved,
                Hold::ZeroOutput,
                Hold::Inputs,
                Hold::Charge,
                Hold::FewMatches,
                Hold::FewDays,
                Hold::ZeroBaseline,
            ] {
                assert!(!label(lang, why).is_empty());
            }
        }
        let old = describe(&stats, LanguageId::Japanese, at + 3 * 3600000);
        assert!(old.contains("—") && old.contains("古い") && !old.contains("30,000"));
        stats.progress.snapshot = Snapshot {
            pt: 5.,
            end: at,
            expires: at + 1,
            hold: Hold::Measuring,
            ..Snapshot::default()
        };
        let pending = describe(&stats, LanguageId::Japanese, at);
        assert!(pending.contains("5 / 10 pt") && pending.contains("補正燃費 B   —"));
    }

    #[test]
    fn previous_rate_is_only_a_dated_hover_note() {
        let mut stats = Statistics::new(Options {
            enabled: true,
            ..Options::default()
        });
        stats.progress.phase = Phase::Ready;
        stats.progress.snapshot = Snapshot {
            end: 1767229200000,
            expires: 1767236400000,
            hold: Hold::FewMatches,
            last_match: Some((
                1767225600000,
                Rate {
                    value: 75.,
                    low: 61.,
                    high: 91.,
                },
                true,
            )),
            min_mix: Some(0.197),
            rejected_mix: 82,
            ..Snapshot::default()
        };
        let text = describe(&stats, LanguageId::Japanese, 1767229200000);
        for part in [
            "前回成立 B   ≈75",
            "61–91",
            "モデル・推論構成  × 82",
            "19.70%",
            "15%",
            "B   —",
        ] {
            assert!(text.contains(part), "{text}");
        }
        assert!(!describe(&stats, LanguageId::Japanese, 1767236400000).contains("前回成立"));
    }
    #[test]
    fn comparison_period_is_independent_of_backfill_and_survives_restart() {
        let old = r#"{"enabled":true,"days":35,"show_efficiency":true}"#;
        let mut stats = Statistics::new(serde_json::from_str(old).unwrap());
        assert_eq!(stats.options.comparison_days, 28);
        for days in [7, 14, 28] {
            stats.progress.snapshot.end = 123;
            stats.select_comparison(days);
            assert_eq!(stats.progress.snapshot.end, 0);
            let saved = serde_json::to_value(stats.options).unwrap();
            assert_eq!(saved["comparison_days"], days);
            let reloaded: Options = serde_json::from_value(saved).unwrap();
            assert_eq!(reloaded.days, 35);
            assert_eq!(reloaded.comparison_days, days);
            assert!(reloaded.enabled && reloaded.show_efficiency);
            let mut stats = Statistics::new(reloaded);
            stats.progress.phase = Phase::Ready;
            stats.progress.snapshot = Snapshot {
                end: 1000,
                expires: 2000,
                ..Snapshot::default()
            };
            let text = describe(&stats, LanguageId::Japanese, 1010);
            assert!(text.contains(&format!("直前{days}日間")));
        }
        for invalid in ["0", "35", "-1", "null", "\"7\""] {
            let input = format!(r#"{{"enabled":true,"days":90,"comparison_days":{invalid}}}"#);
            let options: Options = serde_json::from_str(&input).unwrap();
            assert_eq!((options.days, options.comparison_days), (90, 28));
            assert!(options.enabled);
        }
    }

    #[test]
    fn t16_every_provider_and_display_toggle_keeps_content_and_height() {
        for providers in 1..8 {
            for mask in 0..8 {
                let mut initial = SettingsFile {
                    show_claude_code: providers & 1 != 0,
                    show_codex: providers & 2 != 0,
                    show_antigravity: providers & 4 != 0,
                    show_session_window: mask & 1 != 0,
                    show_weekly_window: mask & 2 != 0,
                    ..SettingsFile::default()
                };
                initial.statistics.show_efficiency = mask & 4 != 0;
                let s = normalize_settings(initial);
                let only = providers == 2;
                for id in [
                    IDM_SHOW_SESSION_WINDOW,
                    IDM_SHOW_WEEKLY_WINDOW,
                    IDM_SHOW_EFFICIENCY,
                ] {
                    let (mut a, mut b, mut e) = (
                        s.show_session_window,
                        s.show_weekly_window,
                        s.statistics.show_efficiency,
                    );
                    change(&mut a, &mut b, &mut e, only, id);
                    assert!(a || b || (only && e));
                    let visible = e && s.show_codex;
                    let width = extra_width(s.show_codex, a, b, e);
                    assert_eq!(width, if a && b && visible { sc(52) } else { 0 });
                    let rows = a as i32 + b as i32 + (visible && !(a && b)) as i32;
                    assert!((1..=2).contains(&rows));
                    for multi in [false, true] {
                        let (mut f, mut w) = (a, b);
                        normalize_windows(&mut f, &mut w, !multi, e);
                        assert!(f || w || (!multi && e));
                    }
                }
            }
        }
    }
}
