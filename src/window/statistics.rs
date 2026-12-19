//! Win32 collection controls. The UI never opens the database or a rollout.
use super::*;
use usage_statistics::{Collector, Config, Fault, Phase, Progress};

pub(super) const MESSAGE: u32 = WM_APP + 5;
pub(super) const FIRST: u16 = 130;
const INFO: u16 = 131;
const UNKNOWN: u16 = 132;
const PERIOD: u16 = 133;
const DELETE: u16 = 137;
pub(super) const LAST: u16 = 139;
const BACKFILL: [u32; 4] = [7, 35, 90, 0];
const ERASE: [u32; 3] = [7, 28, 0];

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub(super) struct Options {
    pub enabled: bool,
    pub days: u32,
    pub include_unknown: bool,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            enabled: false,
            days: 35,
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
    fn busy(&self) -> bool {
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
            Ok(c) => {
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

fn tr(language: LanguageId, ja: &'static str, en: &'static str) -> &'static str {
    if language == LanguageId::Japanese {
        ja
    } else {
        en
    }
}
fn title(lang: LanguageId) -> &'static str {
    tr(lang, "Codex の統計", "Codex statistics")
}

fn notice(lang: LanguageId) -> &'static str {
    tr(lang,
    "このPCの Codex ログ（アーカイブを含む）から、利用枠・応答別トークン数・実行条件・時間と仮名IDを端末内に保存します。本文や認証情報は保存せず、外部送信やモデル実行は行いません。\n\n元ログを消しても統計は残ります。表示を隠しても収集は続きます。このメニューから収集を停止し、期間別または全件を削除できます。削除期間は再取り込みしません。",
    "Store quotas, response token counts, settings, timing and pseudonymous IDs from local Codex logs and archives on this PC. Statistics never store messages or credentials, upload data or run a model.\n\nRecords remain after source deletion. Hiding the display keeps collection running. Stop collection here to erase recent or all records. Erased periods are excluded from future imports.")
}

fn range(lang: LanguageId, days: u32) -> String {
    if days == 0 {
        tr(lang, "すべて", "All history").into()
    } else if lang == LanguageId::Japanese {
        format!("直近{days}日間")
    } else {
        format!("Last {days} days")
    }
}

fn status(lang: LanguageId, p: &Progress) -> String {
    let label = match p.phase {
        Phase::Starting => tr(lang, "準備中", "Starting"),
        Phase::Scanning => tr(lang, "取り込み中", "Importing"),
        Phase::Ready => tr(lang, "収集中", "Collecting"),
        Phase::Incomplete => tr(
            lang,
            "一部読込失敗・再試行予定",
            "Incomplete import · retry pending",
        ),
        Phase::Stopping => tr(lang, "停止中…", "Stopping…"),
        Phase::Stopped => tr(lang, "収集オフ", "Collection off"),
        Phase::Erasing => tr(lang, "削除中", "Erasing"),
        Phase::Erased => tr(lang, "削除しました", "Erased"),
        Phase::Retry => tr(lang, "自動再試行待ち", "Retry pending"),
        Phase::Failed => tr(lang, "処理できませんでした", "Failed"),
    };
    let reason = match p.fault {
        Some(Fault::NewerVersion) => tr(lang, "新しいDB形式", "Newer database format"),
        Some(Fault::Key) => tr(lang, "仮名化鍵を確認してください", "Check the local key"),
        Some(Fault::Busy) => tr(lang, "DB使用中", "Database busy"),
        Some(_) => tr(
            lang,
            "保存先・空き容量を確認してください",
            "Check storage and available space",
        ),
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
        "{}\n{} {} · {} {}\n{} {}\n%LOCALAPPDATA%\\CodexUsage\\stats.sqlite3\n\n{}",
        status(lang, &p),
        tr(lang, "読込エラー", "Read errors"),
        p.failed,
        tr(lang, "欠測", "Missed"),
        p.missed,
        tr(lang, "取り込み対象", "Import"),
        range(lang, options.days),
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
            "{}\n\n{} {}\n%LOCALAPPDATA%\\CodexUsage\\stats.sqlite3\n\n{}",
            notice(lang),
            tr(lang, "取り込み対象", "Import"),
            range(lang, options.days),
            tr(lang, "収集を開始しますか？", "Start collecting?")
        ),
    )
}

pub(super) fn changed(hwnd: HWND) {
    let alert = lock_state().as_mut().is_some_and(|s| s.statistics.update());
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
    if busy || (o.enabled && id != FIRST) {
        return;
    }
    if id == FIRST && !o.enabled && !consent(hwnd, lang, o) {
        return;
    }
    let erase = if (DELETE..=LAST).contains(&id) {
        let days = ERASE[(id - DELETE) as usize];
        let msg=format!("{}\n\n{}",range(lang,days),tr(lang,
           "この期間の統計を削除し、再取り込みを停止しますか？ 元のCodexログは変更しません。元に戻せません。",
           "Erase these statistics and exclude this period from future imports? Source logs are unchanged. This cannot be undone."));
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
        } else if id == UNKNOWN {
            stats.options.include_unknown = !o.include_unknown;
        } else if (PERIOD..DELETE).contains(&id) {
            stats.options.days = BACKFILL[(id - PERIOD) as usize];
        }
    }
    if erase.is_none() {
        save_options(hwnd, lang, id == FIRST && o.enabled);
    }
}

pub(super) fn save_options(hwnd: HWND, lang: LanguageId, stopping: bool) {
    if !save_state_settings() {
        let message = if stopping {
            tr(lang, "収集を停止しましたが、設定を保存できませんでした。次回起動時に収集が再開する可能性があります。設定ファイルの書き込み権限と空き容量を確認してください。",
            "Collection stopped for this run. Settings could not be saved. Collection may resume at restart. Check write access and free space.")
        } else {
            tr(
                lang,
                "設定を保存できませんでした。次回起動時には以前の設定が使われます。",
                "Settings could not be saved. The previous settings will apply on restart.",
            )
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
            tr(lang, "収集を停止", "Stop collection")
        } else {
            tr(lang, "収集を開始…", "Start collection…")
        },
        o.enabled,
        busy,
    );
    item(
        INFO,
        &format!(
            "{} · {}…",
            status(lang, &p),
            tr(lang, "保存先と詳細", "Storage & details").replace('&', "&&")
        ),
        false,
        false,
    );
    let _ = AppendMenuW(sub, MF_SEPARATOR, 0, PCWSTR::null());
    let locked = o.enabled || busy;
    item(
        UNKNOWN,
        tr(
            lang,
            "区分不明の出力を参考値に含める",
            "Include unclassified output (provisional)",
        ),
        o.include_unknown,
        locked,
    );
    for (i, &days) in BACKFILL.iter().enumerate() {
        item(
            PERIOD + i as u16,
            &format!("{}  {}", tr(lang, "取り込み", "Import"), range(lang, days)),
            o.days == days,
            locked,
        );
    }
    let _ = AppendMenuW(sub, MF_SEPARATOR, 0, PCWSTR::null());
    for (i, &days) in ERASE.iter().enumerate() {
        item(
            DELETE + i as u16,
            &format!(
                "{}  {}…",
                tr(lang, "統計を削除", "Erase statistics"),
                range(lang, days)
            ),
            false,
            locked,
        );
    }
    let w = native_interop::wide_str(title(lang));
    let _ = AppendMenuW(menu, MF_POPUP, sub.0 as usize, PCWSTR(w.as_ptr()));
}
