//! Win32 collection controls. The UI never opens the database or a rollout.
use super::*;
use usage_statistics::{
    Collector, Config, Coverage, Fault, Hold, Phase, Progress, Snapshot, COMPARISON_DAYS,
    DEFAULT_COMPARISON_DAYS, MIN_DATES, MIN_SIMILAR, TARGET,
};

mod display;
pub(super) use display::{
    badge, details, extra_width, normalize_windows, paint_badge, toggle, Badge,
};

pub(super) const MESSAGE: u32 = WM_APP + 5;
pub(super) const FIRST: u16 = 130;
const INFO: u16 = 131;
const UNKNOWN: u16 = 132;
const PERIOD: u16 = 133;
const DELETE: u16 = 137;
const EXTERNAL: u16 = 140;
const UNSYNCED: u16 = 141;
const COMPARISON: u16 = 142;
pub(super) const LAST: u16 = COMPARISON + COMPARISON_DAYS.len() as u16 - 1;
const BACKFILL: [u32; 4] = [7, 35, 90, 0];
const ERASE: [u32; 3] = [7, 28, 0];

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub(super) struct Options {
    pub enabled: bool,
    pub show_efficiency: bool,
    pub coverage: Coverage,
    pub days: u32,
    #[serde(deserialize_with = "read_comparison_days")]
    pub comparison_days: u32,
    pub include_unknown: bool,
}

// Keep other settings (including consent) intact on a malformed new field.
fn read_comparison_days<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    Ok(usage_statistics::comparison_days(
        value
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or_default(),
    ))
}

impl Default for Options {
    fn default() -> Self {
        Self {
            enabled: false,
            show_efficiency: false,
            coverage: Coverage::Unknown,
            days: 35,
            comparison_days: DEFAULT_COMPARISON_DAYS,
            include_unknown: true,
        }
    }
}

#[derive(Default)]
pub(super) struct Statistics {
    pub options: Options,
    pub collector: Option<Collector>,
    pub progress: Progress,
}

fn config(o: Options) -> Option<Config> {
    let home = std::env::var_os("CODEX_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|p| p.join(".codex")))?;
    Some(Config {
        dir: dirs::data_local_dir()?.join("CodexUsage"),
        home,
        days: o.days,
        comparison_days: o.comparison_days,
        include_unknown: o.include_unknown,
        app: env!("CARGO_PKG_VERSION"),
    })
}

impl Statistics {
    pub fn new(options: Options) -> Self {
        Self {
            options,
            progress: Progress {
                phase: Phase::Stopped,
                ..Progress::default()
            },
            ..Self::default()
        }
    }
    pub(super) fn busy(&self) -> bool {
        matches!(self.progress.phase, Phase::Stopping | Phase::Erasing)
    }
    pub fn launch(&mut self, hwnd: HWND, erase: Option<u32>) {
        let target = SendHwnd::from_hwnd(hwnd);
        let notify = move || unsafe {
            let _ = PostMessageW(target.to_hwnd(), MESSAGE, WPARAM(0), LPARAM(0));
        };
        let result = config(self.options)
            .ok_or(Fault::Storage)
            .and_then(|config| {
                if let Some(days) = erase {
                    let now = usage_statistics::now();
                    let from = if days == 0 {
                        0
                    } else {
                        now.saturating_sub(i64::from(days) * usage_statistics::DAY)
                    };
                    Collector::erase(config, from, now, notify)
                } else {
                    Collector::start(config, notify)
                }
            });
        match result {
            Ok(mut c) => {
                if erase.is_none() && self.options.coverage != Coverage::Unknown {
                    c.set_coverage(self.options.coverage, usage_statistics::now());
                }
                self.progress = if erase.is_some() {
                    Progress {
                        phase: Phase::Erasing,
                        ..Progress::default()
                    }
                } else {
                    c.progress()
                };
                self.collector = Some(c);
            }
            Err(fault) => {
                self.progress = Progress {
                    phase: Phase::Failed,
                    fault: Some(fault),
                    ..Progress::default()
                }
            }
        }
    }

    fn select_comparison(&mut self, days: u32) {
        if self.options.comparison_days != days {
            self.options.comparison_days = days;
            self.progress.snapshot = Snapshot::default();
            if let Some(c) = &self.collector {
                c.set_comparison_days(days);
                // A quick return to the original period can reuse its result.
                self.progress = c.progress();
            }
        }
    }

    fn stop(&mut self) {
        self.options.enabled = false;
        if let Some(c) = self.collector.as_mut() {
            c.stop();
            self.progress = c.progress();
        } else {
            self.progress = Progress {
                phase: Phase::Stopped,
                ..Progress::default()
            };
        }
    }

    pub fn update(&mut self) -> bool {
        let Some(c) = &self.collector else {
            return false;
        };
        let was_erasing = self.progress.phase == Phase::Erasing;
        self.progress = c.progress();
        if matches!(
            self.progress.phase,
            Phase::Stopped | Phase::Erased | Phase::Failed
        ) {
            self.collector = None;
            return was_erasing;
        }
        false
    }
}

fn title(lang: LanguageId) -> &'static str {
    lang.stats().title
}

fn notice(lang: LanguageId) -> &'static str {
    lang.stats().notice
}

fn range(lang: LanguageId, days: u32) -> String {
    if days == 0 {
        lang.stats().all.into()
    } else {
        lang.stats().last.replace("{n}", &days.to_string())
    }
}

fn comparison_range(lang: LanguageId, days: u32) -> String {
    lang.stats().period.replace("{n}", &days.to_string())
}

fn comparison_label(lang: LanguageId, days: u32) -> String {
    format!(
        "{}  {}",
        lang.stats().comparison,
        comparison_range(lang, days)
    )
}

fn status(lang: LanguageId, p: &Progress) -> String {
    let label = match p.phase {
        Phase::Starting => lang.stats().starting,
        Phase::Scanning => lang.stats().scanning,
        Phase::Ready => lang.stats().ready,
        Phase::Incomplete => lang.stats().incomplete,
        Phase::Stopping => lang.stats().stopping,
        Phase::Stopped => lang.stats().off,
        Phase::Erasing => lang.stats().erasing,
        Phase::Erased => lang.stats().erased,
        Phase::Retry => lang.stats().retry,
        Phase::Failed => lang.stats().failed,
    };
    let reason = match p.fault {
        Some(Fault::NewerVersion) => lang.stats().newer,
        Some(Fault::Key) => lang.stats().key,
        Some(Fault::Busy) => lang.stats().busy,
        Some(_) => lang.stats().storage,
        None => "",
    };
    if !reason.is_empty() {
        format!("{label} · {reason}")
    } else if p.phase == Phase::Scanning {
        format!("{label} {}/{}", p.done, p.total)
    } else {
        label.into()
    }
}

fn show_status(hwnd: HWND) {
    let (lang, options, p) = {
        let guard = lock_state();
        let Some(s) = guard.as_ref() else { return };
        (
            s.language,
            s.statistics.options,
            s.statistics.progress.clone(),
        )
    };
    let info = format!(
        "{}\n{} {} · {} {}\n{} {}\n{}\n%LOCALAPPDATA%\\CodexUsage\\stats.sqlite3\n\n{}",
        status(lang, &p),
        lang.stats().errors,
        p.failed,
        lang.stats().missed,
        p.missed,
        lang.stats().import,
        range(lang, options.days),
        comparison_label(lang, options.comparison_days),
        notice(lang)
    );
    show_info_message(hwnd, title(lang), &info);
}

fn confirm(hwnd: HWND, lang: LanguageId, text: &str) -> bool {
    let message = native_interop::wide_str(text);
    let title = native_interop::wide_str(title(lang));
    unsafe {
        MessageBoxW(
            hwnd,
            PCWSTR(message.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
        ) == IDYES
    }
}

pub(super) fn consent(hwnd: HWND, lang: LanguageId, options: Options) -> bool {
    confirm(
        hwnd,
        lang,
        &format!(
            "{}\n\n{} {}\n{}\n%LOCALAPPDATA%\\CodexUsage\\stats.sqlite3\n\n{}",
            notice(lang),
            lang.stats().import,
            range(lang, options.days),
            comparison_label(lang, options.comparison_days),
            lang.stats().ask_start
        ),
    )
}

pub(super) fn changed(hwnd: HWND) {
    let (alert, visible, tooltip_changed) = {
        let mut guard = lock_state();
        let Some(s) = guard.as_mut() else { return };
        let old = badge(s).map(|b| b.value);
        let alert = s.statistics.update();
        let new = badge(s).map(|b| b.value);
        (alert, new.is_some(), old != new)
    };
    if tooltip_changed {
        if let Some(icon) = tray_icon_data_from_state() {
            tray_icon::update(hwnd, &icon.tooltip);
        }
    }
    if visible {
        render_layered();
        schedule_countdown_timer();
    }
    hover::refresh(hwnd);
    if alert {
        show_status(hwnd);
    }
}

pub(super) fn command(hwnd: HWND, id: u16) {
    if gdiplus_text_enabled() {
        return;
    }
    let (lang, o, busy) = {
        let guard = lock_state();
        let Some(s) = guard.as_ref() else { return };
        (s.language, s.statistics.options, s.statistics.busy())
    };
    if id == INFO {
        show_status(hwnd);
        return;
    }
    if busy || (o.enabled && !matches!(id, FIRST | EXTERNAL | UNSYNCED | COMPARISON..=LAST)) {
        return;
    }
    if id == FIRST && !o.enabled && !consent(hwnd, lang, o) {
        return;
    }
    let erase = if (DELETE..EXTERNAL).contains(&id) {
        let days = ERASE[(id - DELETE) as usize];
        let msg = format!("{}\n\n{}", range(lang, days), lang.stats().ask_erase);
        if !confirm(hwnd, lang, &msg) {
            return;
        }
        Some(days)
    } else {
        None
    };
    {
        let mut guard = lock_state();
        let Some(s) = guard.as_mut() else { return };
        let stats = &mut s.statistics;
        if stats.busy() || stats.options != o {
            return;
        }
        if let Some(days) = erase {
            stats.launch(hwnd, Some(days));
        } else if id == FIRST {
            if o.enabled {
                stats.stop();
            } else {
                stats.options.enabled = true;
                stats.launch(hwnd, None);
            }
        } else if matches!(id, EXTERNAL | UNSYNCED) {
            let mode = if id == EXTERNAL {
                Coverage::External
            } else {
                Coverage::Unsynced
            };
            stats.options.coverage = if o.coverage == mode {
                Coverage::Unknown
            } else {
                mode
            };
            if let Some(c) = &mut stats.collector {
                c.set_coverage(stats.options.coverage, usage_statistics::now());
                stats.progress.snapshot = Snapshot::default();
            }
        } else if (COMPARISON..=LAST).contains(&id) {
            stats.select_comparison(COMPARISON_DAYS[(id - COMPARISON) as usize]);
        } else if id == UNKNOWN {
            stats.options.include_unknown = !o.include_unknown;
        } else if (PERIOD..DELETE).contains(&id) {
            stats.options.days = BACKFILL[(id - PERIOD) as usize];
        }
    }
    render_layered();
    sync_tray_icons(hwnd);
    if erase.is_none() {
        save_options(hwnd, lang, id == FIRST && o.enabled);
    }
}

pub(super) fn save_options(hwnd: HWND, lang: LanguageId, stopping: bool) {
    if !save_state_settings() {
        let message = if stopping {
            lang.stats().stop_error
        } else {
            lang.stats().save_error
        };
        show_info_message(hwnd, title(lang), message);
    }
}

pub(super) unsafe fn append(menu: HMENU, lang: LanguageId) {
    if gdiplus_text_enabled() {
        return;
    }
    let (o, busy, p) = {
        let guard = lock_state();
        let Some(s) = guard.as_ref() else { return };
        (
            s.statistics.options,
            s.statistics.busy(),
            s.statistics.progress.clone(),
        )
    };
    append_options(menu, lang, o, busy, &p);
}

unsafe fn append_options(menu: HMENU, lang: LanguageId, o: Options, busy: bool, p: &Progress) {
    let Ok(sub) = CreatePopupMenu() else { return };
    let item = |id: u16, text: &str, checked: bool, disabled: bool| {
        let w = native_interop::wide_str(text);
        let mut flags = MENU_ITEM_FLAGS(0);
        if disabled {
            flags |= MF_GRAYED;
        }
        if checked {
            flags |= MF_CHECKED;
        }
        let _ = AppendMenuW(sub, flags, id as usize, PCWSTR(w.as_ptr()));
    };
    item(
        FIRST,
        if o.enabled {
            lang.stats().stop
        } else {
            lang.stats().start
        },
        o.enabled,
        busy,
    );
    item(
        INFO,
        &format!(
            "{} · {}…",
            status(lang, p),
            lang.stats().details.replace('&', "&&")
        ),
        false,
        false,
    );
    if let Ok(periods) = CreatePopupMenu() {
        for (i, &days) in COMPARISON_DAYS.iter().enumerate() {
            let name = native_interop::wide_str(&comparison_range(lang, days));
            let _ = AppendMenuW(
                periods,
                MENU_ITEM_FLAGS(0),
                COMPARISON as usize + i,
                PCWSTR(name.as_ptr()),
            );
        }
        if let Some(selected) = COMPARISON_DAYS
            .iter()
            .position(|&days| days == o.comparison_days)
        {
            let _ = CheckMenuRadioItem(
                periods,
                COMPARISON.into(),
                LAST.into(),
                COMPARISON as u32 + selected as u32,
                MF_BYCOMMAND.0,
            );
        }
        let name = native_interop::wide_str(&comparison_label(lang, o.comparison_days));
        let flags = if busy { MF_POPUP | MF_GRAYED } else { MF_POPUP };
        if AppendMenuW(sub, flags, periods.0 as usize, PCWSTR(name.as_ptr())).is_err() {
            let _ = DestroyMenu(periods);
        }
    }
    let _ = AppendMenuW(sub, MF_SEPARATOR, 0, PCWSTR::null());
    item(
        EXTERNAL,
        lang.stats().external,
        o.coverage == Coverage::External,
        busy,
    );
    item(
        UNSYNCED,
        lang.stats().unsynced,
        o.coverage == Coverage::Unsynced,
        busy,
    );
    let _ = AppendMenuW(sub, MF_SEPARATOR, 0, PCWSTR::null());
    let locked = o.enabled || busy;
    item(UNKNOWN, lang.stats().unknown, o.include_unknown, locked);
    for (i, &days) in BACKFILL.iter().enumerate() {
        item(
            PERIOD + i as u16,
            &format!("{}  {}", lang.stats().import, range(lang, days)),
            o.days == days,
            locked,
        );
    }
    let _ = AppendMenuW(sub, MF_SEPARATOR, 0, PCWSTR::null());
    for (i, &days) in ERASE.iter().enumerate() {
        item(
            DELETE + i as u16,
            &format!("{}  {}…", lang.stats().erase, range(lang, days)),
            false,
            locked,
        );
    }
    let w = native_interop::wide_str(title(lang));
    if AppendMenuW(menu, MF_POPUP, sub.0 as usize, PCWSTR(w.as_ptr())).is_err() {
        let _ = DestroyMenu(sub);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_comparison_menu_is_selectable_during_collection_in_every_language() {
        for lang in LanguageId::ALL {
            for days in COMPARISON_DAYS {
                let options = Options {
                    comparison_days: days,
                    enabled: true,
                    ..Options::default()
                };
                // Construct the actual native menu in memory without displaying it.
                unsafe {
                    let root = CreatePopupMenu().unwrap();
                    append_options(root, lang, options, false, &Progress::default());
                    let stats = GetSubMenu(root, 0);
                    let periods = GetSubMenu(stats, 2);
                    assert_eq!(GetMenuItemCount(periods), 3);
                    assert_eq!(GetMenuState(stats, 2, MF_BYPOSITION) & MF_GRAYED.0, 0);
                    let mut buf = [0u16; 256];
                    let len = GetMenuStringW(stats, 2, Some(&mut buf), MF_BYPOSITION);
                    let label = String::from_utf16(&buf[..len as usize]).unwrap();
                    assert!(label.contains(&days.to_string()) && !label.contains("{n}"));
                    assert!(!lang.stats().comparison.is_empty());
                    for (i, choice) in COMPARISON_DAYS.into_iter().enumerate() {
                        let id = GetMenuItemID(periods, i as i32);
                        assert_eq!(id, u32::from(COMPARISON) + i as u32);
                        let state = GetMenuState(periods, id, MF_BYCOMMAND);
                        assert_eq!(state & MF_GRAYED.0, 0);
                        assert_eq!(state & MF_CHECKED.0 != 0, days == choice);
                    }
                    let import = GetMenuState(stats, u32::from(PERIOD + 1), MF_BYCOMMAND);
                    assert_ne!(import, u32::MAX);
                    assert_ne!(import & MF_GRAYED.0, 0);
                    assert_ne!(import & MF_CHECKED.0, 0);
                    DestroyMenu(root).unwrap();
                }
            }
        }
    }
}
