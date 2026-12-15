use super::*;
use crate::localization::Strings;
use std::fmt::Write;

impl Snapshot {
    // The clock only changes the countdown and validity. Budgets, rates and
    // outcomes are the values at the last observation, just like the bars.
    pub fn details(
        self,
        strings: Strings,
        now: SystemTime,
        local: fn(Option<SystemTime>) -> Option<String>,
    ) -> String {
        let t = strings.pace;
        let mut text = String::new();
        for (label, a, unit) in [
            (strings.session_window, self.session, t.hour),
            (strings.weekly_window, self.weekly, t.day),
        ] {
            let status = match a.level {
                Level::Pending => t.pending,
                Level::Normal => t.normal,
                Level::Surplus => t.surplus,
                Level::Caution => t.caution,
                Level::Warning => t.warning,
            };
            let reason = match a.basis {
                Basis::Missing => t.missing,
                Basis::UnknownReset => t.unknown,
                Basis::Expired => t.expired,
                Basis::Stale => t.stale,
                Basis::ClockReversed => t.clock,
                Basis::Provisional => t.provisional,
                Basis::QuarterHour => t.short,
                Basis::Hour => t.hourly,
                Basis::Variable => t.variable,
                Basis::FirstDay => t.first_day,
                Basis::Gap => t.gap,
                Basis::Exhausted => t.exhausted,
                Basis::Blended | Basis::Daily => "",
            };
            let _ = writeln!(text, "{label}   {status}");
            if !reason.is_empty() {
                let _ = writeln!(text, "{reason}");
            }
            if a.easing {
                let _ = writeln!(text, "{}", t.easing);
            }
            let remaining = a
                .section
                .remaining()
                .map(|v| format!("{v:.1}%"))
                .unwrap_or_else(|| "--".into());
            let until = a
                .section
                .resets_at
                .filter(|_| a.basis != Basis::UnknownReset)
                .and_then(|reset| reset.duration_since(now).ok())
                .map(|d| duration_label(d.as_secs(), strings))
                .unwrap_or_else(|| "--".into());
            let _ = writeln!(
                text,
                "{} {remaining}   ·   {} {until}",
                t.remaining, t.time_left
            );
            let rate = |v: Option<f64>| {
                v.map(|v| format!("{v:.1} {unit}"))
                    .unwrap_or_else(|| "--".into())
            };
            let _ = writeln!(
                text,
                "{} {}   ·   {} {}",
                t.budget,
                rate(a.budget),
                t.forecast,
                rate(a.forecast)
            );
            if let Some((average, span)) = a.average {
                let _ = writeln!(
                    text,
                    "{} {}  ·  {}",
                    t.average,
                    rate(Some(average)),
                    duration_label(span.as_secs(), strings)
                );
            }
            match a.outcome {
                Some(Outcome::RunsOut(at)) if a.basis != Basis::Exhausted => {
                    let _ = writeln!(
                        text,
                        "{} {}",
                        t.runs_out,
                        local(Some(at)).unwrap_or_else(|| "--".into())
                    );
                }
                Some(Outcome::Left(v)) => {
                    let _ = writeln!(text, "{} {v:.1}%", t.left);
                }
                _ => {}
            }
            let _ = writeln!(
                text,
                "{} {}\n",
                t.updated,
                local(a.observed_at).unwrap_or_else(|| "--".into())
            );
        }
        text.push_str(t.note);
        text
    }
}

fn duration_label(total: u64, strings: Strings) -> String {
    let mut parts = Vec::new();
    for (value, suffix) in [
        (total / 86400, strings.day_suffix),
        ((total / 3600) % 24, strings.hour_suffix),
        ((total / 60) % 60, strings.minute_suffix),
    ] {
        if value > 0 {
            parts.push(format!("{value}{suffix}"));
        }
    }
    if parts.is_empty() {
        format!("{total}{}", strings.second_suffix)
    } else {
        parts.join(" ")
    }
}
