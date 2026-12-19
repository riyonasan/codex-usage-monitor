use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use windows::core::PCWSTR;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::GdiPlus::{
    FontStyleRegular, GdipCreateFont, GdipCreateFontFamilyFromName, GdipCreateFromHDC,
    GdipCreateSolidFill, GdipCreateStringFormat, GdipDeleteBrush, GdipDeleteFont,
    GdipDeleteFontFamily, GdipDeleteGraphics, GdipDeleteStringFormat, GdipDrawString,
    GdipSetStringFormatAlign, GdipSetStringFormatLineAlign, GdipSetTextRenderingHint,
    GdiplusStartup, GdiplusStartupInput, GpBrush, GpFont, GpFontFamily, GpGraphics, GpSolidFill,
    GpStringFormat, RectF, StringAlignmentCenter, StringAlignmentNear, StringFormatFlagsNoWrap,
    TextRenderingHintAntiAliasGridFit, UnitPixel,
};
use windows::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};
use windows::Win32::UI::Accessibility::HWINEVENTHOOK;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::Shell::ExtractIconExW;
use windows::Win32::UI::WindowsAndMessaging::*;

mod hover;
mod statistics;

use crate::diagnose;
use crate::localization::{self, LanguageId, Strings};
use crate::models::{AppUsageData, CodexAccount, UsageWindowKind};
use crate::native_interop::{
    self, Color, TIMER_COUNTDOWN, TIMER_POLL, TIMER_UPDATE_CHECK, WM_APP_TRAY, WM_APP_USAGE_UPDATED,
};
use crate::pace;
use crate::poller::{self, Provider};
use crate::polling::{self, Clock, Trigger};
use crate::theme;
use crate::tray_icon;
use crate::updater::{self, InstallChannel, ReleaseDescriptor, UpdateCheckResult};

/// Wrapper to make HWND sendable across threads (safe for PostMessage usage)
#[derive(Clone, Copy)]
struct SendHwnd(isize);

unsafe impl Send for SendHwnd {}

impl SendHwnd {
    fn from_hwnd(hwnd: HWND) -> Self {
        Self(hwnd.0 as isize)
    }
    fn to_hwnd(self) -> HWND {
        HWND(self.0 as *mut _)
    }
}

/// Shared application state
struct AppState {
    hwnd: SendHwnd,
    taskbar_hwnd: Option<HWND>,
    tray_notify_hwnd: Option<HWND>,
    win_event_hook: Option<HWINEVENTHOOK>,
    is_dark: bool,
    embedded: bool,
    language_override: Option<LanguageId>,
    language: LanguageId,
    install_channel: InstallChannel,

    session_percent: Option<f64>,
    session_text: String,
    weekly_percent: Option<f64>,
    weekly_text: String,
    codex_session_text: String,
    codex_weekly_text: String,
    antigravity_session_percent: Option<f64>,
    antigravity_session_text: String,
    antigravity_weekly_percent: Option<f64>,
    antigravity_weekly_text: String,
    claude_code_available: bool,
    show_claude_code: bool,
    show_codex: bool,
    show_antigravity: bool,
    show_session_window: bool,
    show_weekly_window: bool,
    alert_threshold_percent: u8,
    notified_quota_windows: BTreeSet<String>,
    codex_alert_account: Option<CodexAccount>,

    data: Option<AppUsageData>,
    pace_snapshot: pace::Snapshot,

    poll_interval_ms: u32,
    allow_model_calls: bool,
    polling: polling::Controller,
    statistics: statistics::Statistics,
    update_status: UpdateStatus,
    last_update_check_unix: Option<u64>,

    taskbar_index: usize,
    taskbar_monitor_id: Option<String>,
    taskbar_exact_only: bool,
    tray_offset: i32,
    dragging: bool,
    drag_start_mouse_x: i32,
    drag_start_client_x: i32,
    drag_start_offset: i32,

    widget_visible: bool,
}

#[derive(Clone, Debug)]
enum UpdateStatus {
    Idle,
    Checking,
    Applying,
    UpToDate,
    Available(ReleaseDescriptor),
}

const POLL_1_MIN: u32 = 60_000;
const POLL_5_MIN: u32 = 300_000;
const POLL_15_MIN: u32 = 900_000;
const POLL_1_HOUR: u32 = 3_600_000;

// Menu item IDs for update frequency
const IDM_FREQ_1MIN: u16 = 10;
const IDM_FREQ_5MIN: u16 = 11;
const IDM_FREQ_15MIN: u16 = 12;
const IDM_FREQ_1HOUR: u16 = 13;
const IDM_START_WITH_WINDOWS: u16 = 20;
const IDM_RESET_POSITION: u16 = 30;
const IDM_VERSION_ACTION: u16 = 31;
const IDM_PACE_DETAILS: u16 = 32;
const IDM_ALLOW_MODEL_CALLS: u16 = 33;
const IDM_LANG_SYSTEM: u16 = 40;
const IDM_LANG_ENGLISH: u16 = 41;
const IDM_LANG_DUTCH: u16 = 42;
const IDM_LANG_SPANISH: u16 = 43;
const IDM_LANG_FRENCH: u16 = 44;
const IDM_LANG_GERMAN: u16 = 45;
const IDM_LANG_JAPANESE: u16 = 46;
const IDM_LANG_KOREAN: u16 = 47;
const IDM_LANG_TRADITIONAL_CHINESE: u16 = 48;
const IDM_LANG_RUSSIAN: u16 = 49;
const IDM_LANG_PORTUGUESE_BRAZIL: u16 = 50;
const IDM_LANG_SIMPLIFIED_CHINESE: u16 = 51;
const IDM_MODEL_CLAUDE_CODE: u16 = 60;
const IDM_MODEL_CODEX: u16 = 61;
const IDM_MODEL_ANTIGRAVITY: u16 = 62;
const IDM_SHOW_SESSION_WINDOW: u16 = 71;
const IDM_SHOW_WEEKLY_WINDOW: u16 = 72;
const IDM_SHOW_EFFICIENCY: u16 = 73;
const IDM_ALERT_OFF: u16 = 80;
const IDM_ALERT_10: u16 = 81;
const IDM_ALERT_20: u16 = 82;
const IDM_ALERT_30: u16 = 83;
const IDM_MONITOR_BASE: u16 = 100;

const WM_DPICHANGED_MSG: u32 = 0x02E0;
const WM_APP_UPDATE_CHECK_COMPLETE: u32 = WM_APP + 2;
const WM_APP_RESTORE_TASKBAR_ORDER: u32 = WM_APP + 4;
const TRAY_ICON_UPDATE_REPOSITION_SUPPRESS_MS: u64 = 750;

/// How often the watchdog thread polls for an explorer.exe restart (which
/// recreates the taskbar and wipes our tray-icon registration).
const TASKBAR_WATCH_INTERVAL_SECS: u64 = 2;

static SUPPRESS_TRAY_REPOSITION_UNTIL: Mutex<Option<Instant>> = Mutex::new(None);

/// Current system DPI (96 = 100% scaling, 144 = 150%, 192 = 200%, etc.)
static CURRENT_DPI: AtomicU32 = AtomicU32::new(96);

/// Set only for an intentional application close (for example, a portable
/// self-update).  A taskbar/Explorer teardown can destroy the child window
/// without sending WM_CLOSE; that case must remain alive for the watchdog to
/// relaunch a fresh embedded instance.
static EXIT_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Scale a base pixel value (designed at 96 DPI) to the current DPI.
fn sc(px: i32) -> i32 {
    let dpi = CURRENT_DPI.load(Ordering::Relaxed);
    (px as f64 * dpi as f64 / 96.0).round() as i32
}

/// Re-query the monitor DPI for our window and update the cached value.
/// Uses GetDpiForWindow which returns the live DPI (unlike GetDpiForSystem
/// which is cached at process startup and never changes).
fn refresh_dpi() {
    let hwnd = {
        let state = lock_state();
        state.as_ref().map(|s| s.hwnd.to_hwnd())
    };
    if let Some(hwnd) = hwnd {
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        if dpi > 0 {
            CURRENT_DPI.store(dpi, Ordering::Relaxed);
        }
    }
}

/// Spacing below which two relaunches are treated as a storm (e.g. explorer.exe
/// crash-looping); when detected we back off instead of spawning in a tight loop.
const RELAUNCH_THROTTLE_SECS: u64 = 10;
const RELAUNCH_BACKOFF_SECS: u64 = 30;
/// Environment flag set on a relaunched child so it waits for the previous
/// instance's single-instance mutex instead of exiting immediately.
const ENV_RELAUNCH: &str = "CODEX_USAGE_RELAUNCH";
/// Unix timestamp (seconds) of the relaunch that spawned this process, passed to
/// the child so it can detect a relaunch storm.
const ENV_LAST_RELAUNCH_UNIX: &str = "CODEX_USAGE_LAST_RELAUNCH_UNIX";

/// Relaunch the widget as a fresh process after explorer.exe has restarted.
///
/// When the shell restarts it destroys our embedded child window outright (the
/// window is gone, not merely orphaned - `IsWindow` returns false) and leaves
/// the UI thread parked in `GetMessage` with no window to recreate in place.
/// Spawning a clean new process - which re-embeds into the freshly created
/// taskbar - and exiting this one is the robust recovery. The child is flagged
/// via `ENV_RELAUNCH` so it waits for this instance's single-instance mutex to
/// be released before taking over (see the guard in `run`).
fn relaunch_self() {
    // Back off if we are relaunching very soon after the relaunch that spawned
    // us: that signals the shell is crash-looping, not a one-off restart.
    let now = now_unix_secs();
    let last = std::env::var(ENV_LAST_RELAUNCH_UNIX)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    if last != 0 && now.saturating_sub(last) < RELAUNCH_THROTTLE_SECS {
        diagnose::log("relaunch storm detected; backing off before relaunching");
        std::thread::sleep(Duration::from_secs(RELAUNCH_BACKOFF_SECS));
    }

    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            diagnose::log_error("watchdog: unable to resolve current executable", error);
            return;
        }
    };

    let args: Vec<String> = std::env::args().skip(1).collect();
    match std::process::Command::new(exe)
        .args(&args)
        .env(ENV_RELAUNCH, "1")
        .env(ENV_LAST_RELAUNCH_UNIX, now.to_string())
        .spawn()
    {
        Ok(_) => {
            diagnose::log("watchdog: relaunched fresh instance, exiting old one");
            std::process::exit(0);
        }
        Err(error) => {
            diagnose::log_error("watchdog: unable to spawn relaunched instance", error);
        }
    }
}

/// Detect explorer.exe restarts and recover from them.
///
/// Once explorer destroys the taskbar, our embedded child window is destroyed
/// and the UI message loop is dead, so recovery cannot happen in-process. This
/// dedicated thread (independent of the dead message loop) polls the taskbar
/// handle and, when it changes, relaunches the widget as a fresh process.
fn spawn_taskbar_watchdog() {
    std::thread::spawn(move || {
        let mut pending = None;
        loop {
            std::thread::sleep(Duration::from_secs(TASKBAR_WATCH_INTERVAL_SECS));
            let (stored, desired_monitor_id, exact_only, hwnd) = {
                let state = lock_state();
                state
                    .as_ref()
                    .map(|s| {
                        (
                            s.taskbar_hwnd,
                            s.taskbar_monitor_id.clone(),
                            s.taskbar_exact_only,
                            s.hwnd.to_hwnd(),
                        )
                    })
                    .unwrap_or((None, None, false, HWND::default()))
            };
            let Some(old) = stored else {
                // Explorer may not have created any taskbars when we started.
                if !hwnd.is_invalid() && !native_interop::find_taskbars().is_empty() {
                    relaunch_self();
                }
                continue;
            };
            // The taskbar can destroy an embedded child during display/power
            // reconfiguration while leaving the old taskbar handle unchanged.
            // Check our own HWND as well as the taskbar HWND so the watchdog does
            // not miss that case.
            let own_window_gone = unsafe { !IsWindow(hwnd).as_bool() };
            let taskbars = native_interop::find_taskbars();
            let taskbar_changed =
                !taskbars.is_empty() && !taskbars.iter().any(|bar| bar.hwnd == old);
            let (preferred, strict) =
                preferred_taskbar(&taskbars, desired_monitor_id.as_deref(), exact_only);
            if strict && !exact_only {
                {
                    let mut state = lock_state();
                    let Some(s) = state.as_mut() else { continue };
                    if s.taskbar_monitor_id != desired_monitor_id {
                        continue;
                    }
                    s.taskbar_exact_only = true;
                }
                save_state_settings();
            }
            let target = preferred.map(|i| taskbars[i].hwnd);
            // Explorer can expose incomplete layouts during a display change.
            // Only move a surviving widget after the same target appears twice.
            let candidate = target.filter(|&h| h != old);
            let preferred_monitor_returned = stable_target(&mut pending, candidate);
            if own_window_gone
                || (taskbar_changed && unsafe { !IsWindow(old).as_bool() })
                || preferred_monitor_returned
            {
                // Do not undo a menu selection or drag made during enumeration.
                if !lock_state().as_ref().is_some_and(|s| {
                    s.taskbar_hwnd == stored
                        && s.taskbar_monitor_id == desired_monitor_id
                        && (own_window_gone || !s.dragging)
                }) {
                    pending = None;
                    continue;
                }
                if own_window_gone {
                    diagnose::log(format!(
                        "watchdog: embedded window destroyed hwnd={:?} taskbar={:?} -> relaunching",
                        hwnd.0, old.0
                    ));
                } else if preferred_monitor_returned {
                    diagnose::log(format!(
                        "watchdog: preferred monitor returned id={:?} current_taskbar={:?} -> relaunching",
                        desired_monitor_id, old.0
                    ));
                } else {
                    let new = taskbars[0].hwnd;
                    diagnose::log(format!(
                        "watchdog: taskbar changed old={:?} new={:?} -> relaunching",
                        old.0, new.0
                    ));
                }
                relaunch_self();
            } else {
                // Display recovery can reorder surviving taskbar children later
                // than the power/display message. Reuse the existing watchdog.
                unsafe {
                    let _ = PostMessageW(hwnd, WM_APP_RESTORE_TASKBAR_ORDER, WPARAM(0), LPARAM(0));
                }
            }
        }
    });
}

fn load_embedded_app_icons() -> (HICON, HICON) {
    unsafe {
        let mut exe_buf = [0u16; 260];
        let len = GetModuleFileNameW(None, &mut exe_buf) as usize;
        if len == 0 {
            return (HICON::default(), HICON::default());
        }

        let mut large_icon = HICON::default();
        let mut small_icon = HICON::default();
        let extracted = ExtractIconExW(
            PCWSTR::from_raw(exe_buf.as_ptr()),
            0,
            Some(&mut large_icon),
            Some(&mut small_icon),
            1,
        );

        if extracted == 0 {
            (HICON::default(), HICON::default())
        } else {
            (large_icon, small_icon)
        }
    }
}

unsafe impl Send for AppState {}

static STATE: Mutex<Option<AppState>> = Mutex::new(None);
/// Identities displayed in the open monitor submenu. WM_COMMAND resolves
/// through this snapshot so a transient enumeration reorder cannot select a
/// different monitor than the one the user clicked.
static MONITOR_MENU_IDS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Lock STATE safely, recovering from poisoned mutex
fn lock_state() -> MutexGuard<'static, Option<AppState>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

const SETTINGS_DIR: &str = "CodexUsage";
const LEGACY_SETTINGS_DIR: &str = "ClaudeCodeUsageMonitor";

fn appdata_path(directory: &str) -> PathBuf {
    let appdata = std::env::var("APPDATA").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(appdata).join(directory).join("settings.json")
}

fn settings_path() -> PathBuf {
    renderer_settings_path(appdata_path(SETTINGS_DIR), gdiplus_text_enabled())
}

// The optional font comparison process can coexist with the normal widget.
// Never let its stale copy of preferences restart the primary collector.
fn renderer_settings_path(path: PathBuf, comparison: bool) -> PathBuf {
    if comparison {
        path.with_file_name("font-test.settings.json")
    } else {
        path
    }
}

fn renderer_settings(mut settings: SettingsFile, comparison: bool) -> SettingsFile {
    if comparison {
        settings.statistics = statistics::Options::default();
    }
    normalize_settings(settings)
}

fn legacy_settings_path() -> PathBuf {
    appdata_path(LEGACY_SETTINGS_DIR)
}

#[derive(Debug, Serialize, Deserialize)]
struct SettingsFile {
    #[serde(default)]
    statistics: statistics::Options,
    #[serde(default)]
    tray_offset: i32,
    #[serde(default, skip_serializing)]
    taskbar_index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    taskbar_monitor_id: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    taskbar_exact_only: bool,
    #[serde(default = "default_poll_interval")]
    poll_interval_ms: u32,
    #[serde(default)]
    allow_model_calls: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_update_check_unix: Option<u64>,
    #[serde(default = "default_widget_visible")]
    widget_visible: bool,
    #[serde(default = "default_show_claude_code")]
    show_claude_code: bool,
    #[serde(default = "default_show_codex")]
    show_codex: bool,
    #[serde(default = "default_show_antigravity")]
    show_antigravity: bool,
    #[serde(default = "default_show_usage_window")]
    show_session_window: bool,
    #[serde(default = "default_show_usage_window")]
    show_weekly_window: bool,
    #[serde(default)]
    alert_threshold_percent: u8,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    notified_quota_windows: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    codex_alert_account: Option<CodexAccount>,
}

impl Default for SettingsFile {
    fn default() -> Self {
        Self {
            statistics: statistics::Options::default(),
            tray_offset: 0,
            taskbar_index: 0,
            taskbar_monitor_id: None,
            taskbar_exact_only: false,
            poll_interval_ms: default_poll_interval(),
            allow_model_calls: false,
            language: None,
            last_update_check_unix: None,
            widget_visible: true,
            show_claude_code: false,
            show_codex: true,
            show_antigravity: false,
            show_session_window: true,
            show_weekly_window: true,
            alert_threshold_percent: 0,
            notified_quota_windows: Vec::new(),
            codex_alert_account: None,
        }
    }
}

fn default_poll_interval() -> u32 {
    POLL_15_MIN
}

fn default_widget_visible() -> bool {
    true
}

fn default_show_claude_code() -> bool {
    false
}

fn default_show_codex() -> bool {
    true
}

fn default_show_antigravity() -> bool {
    false
}

fn default_show_usage_window() -> bool {
    true
}

fn load_settings() -> SettingsFile {
    let current_path = settings_path();
    let comparison = gdiplus_text_enabled();
    let legacy_path = if comparison {
        appdata_path(SETTINGS_DIR)
    } else {
        legacy_settings_path()
    };
    let (settings, migrated) = load_settings_from_paths(&current_path, &legacy_path)
        .unwrap_or_else(|| (SettingsFile::default(), false));
    let settings = renderer_settings(settings, comparison);
    if migrated {
        save_settings(&settings);
        diagnose::log(format!(
            "migrated settings from {} to {}",
            legacy_path.display(),
            current_path.display()
        ));
    }
    settings
}

fn apply_claude_code_availability(
    show_claude: &mut bool,
    show_codex: &mut bool,
    show_antigravity: bool,
    available: bool,
) -> bool {
    if !*show_claude || available {
        return false;
    }
    *show_claude = false;
    if !show_antigravity {
        *show_codex = true;
    }
    true
}

// The CLI check can start WSL and wait on multiple distros. Never perform
// this probe on the thread that owns the taskbar window.
fn check_claude_availability() -> bool {
    let available = poller::claude_code_credentials_available();
    let mut state = lock_state();
    let Some(s) = state.as_mut() else {
        return false;
    };
    s.claude_code_available = available;
    apply_claude_code_availability(
        &mut s.show_claude_code,
        &mut s.show_codex,
        s.show_antigravity,
        available,
    )
}

fn load_settings_from_paths(
    current_path: &std::path::Path,
    legacy_path: &std::path::Path,
) -> Option<(SettingsFile, bool)> {
    if let Ok(content) = std::fs::read_to_string(current_path) {
        return serde_json::from_str(&content)
            .ok()
            .map(|settings| (settings, false));
    }

    let content = std::fs::read_to_string(legacy_path).ok()?;
    serde_json::from_str(&content)
        .ok()
        .map(|settings| (settings, true))
}

fn normalize_settings(mut settings: SettingsFile) -> SettingsFile {
    if !matches!(settings.statistics.days, 0 | 7 | 35 | 90) {
        settings.statistics.days = 35;
    }
    if !settings.show_claude_code && !settings.show_codex && !settings.show_antigravity {
        settings.show_codex = true;
    }
    statistics::normalize_windows(
        &mut settings.show_session_window,
        &mut settings.show_weekly_window,
        settings.show_codex && !settings.show_claude_code && !settings.show_antigravity,
        settings.statistics.show_efficiency,
    );
    if !matches!(settings.alert_threshold_percent, 0 | 10 | 20 | 30) {
        settings.alert_threshold_percent = 0;
    }
    // Prior versions stored provider:window:deadline. Attribute those
    // notifications to the threshold saved with them before it can change.
    if settings.alert_threshold_percent != 0 {
        for key in &mut settings.notified_quota_windows {
            if key.matches(':').count() == 2 {
                *key = format!("{key}:{}", settings.alert_threshold_percent);
            }
        }
    }
    settings.notified_quota_windows.sort();
    settings.notified_quota_windows.dedup();
    settings
}

fn write_settings(path: &std::path::Path, settings: &SettingsFile) -> std::io::Result<()> {
    use std::{fs, io::Write};
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_vec_pretty(settings)?;
    let pending = path.with_extension(format!(
        "{}.{}.tmp",
        std::process::id(),
        usage_statistics::now()
    ));
    let mut file = fs::File::create_new(&pending)?;
    let result = file.write_all(&json);
    drop(file);
    let result = result.and_then(|_| fs::rename(&pending, path));
    if result.is_err() {
        let _ = fs::remove_file(pending);
    }
    result
}

fn save_settings(settings: &SettingsFile) -> bool {
    write_settings(&settings_path(), settings).is_ok()
}

fn save_state_settings() -> bool {
    let state = lock_state();
    if let Some(s) = state.as_ref() {
        return save_settings(&SettingsFile {
            statistics: s.statistics.options,
            tray_offset: s.tray_offset,
            taskbar_index: s.taskbar_index,
            taskbar_monitor_id: s.taskbar_monitor_id.clone(),
            taskbar_exact_only: s.taskbar_exact_only,
            poll_interval_ms: s.poll_interval_ms,
            allow_model_calls: s.allow_model_calls,
            language: s
                .language_override
                .map(|language| language.code().to_string()),
            last_update_check_unix: s.last_update_check_unix,
            widget_visible: s.widget_visible,
            show_claude_code: s.show_claude_code,
            show_codex: s.show_codex,
            show_antigravity: s.show_antigravity,
            show_session_window: s.show_session_window,
            show_weekly_window: s.show_weekly_window,
            alert_threshold_percent: s.alert_threshold_percent,
            notified_quota_windows: s.notified_quota_windows.iter().cloned().collect(),
            codex_alert_account: s.codex_alert_account.filter(|_| {
                s.notified_quota_windows
                    .iter()
                    .any(|key| key.starts_with("codex:"))
            }),
        });
    }
    false
}

fn format_precise_reset_time(resets_at: Option<SystemTime>) -> Option<String> {
    let local = native_interop::system_time_to_local(resets_at?)?;
    Some(format_local_system_time(local))
}

fn format_local_system_time(local: SYSTEMTIME) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute
    )
}

fn service_tooltip(
    service: &str,
    session_text: &str,
    weekly_text: &str,
    show_session_window: bool,
    show_weekly_window: bool,
) -> String {
    let mut parts = Vec::new();
    if show_session_window {
        parts.push(format!("5h {session_text}"));
    }
    if show_weekly_window {
        parts.push(format!("7d {weekly_text}"));
    }
    format!("{service}: {}", parts.join(" | "))
}

fn claude_code_menu_label(
    strings: Strings,
    language: LanguageId,
    claude_code_available: bool,
) -> String {
    if claude_code_available {
        strings.claude_code_model.to_string()
    } else if language == LanguageId::SimplifiedChinese {
        "Claude Code（需登录 CLI）".to_string()
    } else {
        "Claude Code (CLI login required)".to_string()
    }
}

struct QuotaAlert {
    kind: tray_icon::TrayIconKind,
    title: String,
    message: String,
}

// Settings and history may be restored independently. Bind saved alerts
// to the same digest and also retire an early reset with an unchanged date.
fn update_codex_alert_scope(
    notified: &mut BTreeSet<String>,
    owner: &mut Option<CodexAccount>,
    account: Option<CodexAccount>,
    cycles: &pace::CycleChanges,
) {
    let switched = account.zip(*owner).is_some_and(|(new, old)| new != old);
    if account.is_some() {
        *owner = account;
    }
    notified.retain(|key| {
        !((switched || cycles.session) && key.starts_with("codex:session:")
            || (switched || cycles.weekly) && key.starts_with("codex:weekly:"))
    });
}

fn collect_low_quota_alerts(state: &mut AppState, data: &AppUsageData) -> Vec<QuotaAlert> {
    let threshold = state.alert_threshold_percent;
    if threshold == 0 && state.notified_quota_windows.is_empty() {
        return Vec::new();
    }
    let strings = state.language.strings();
    let mut alerts = Vec::new();
    if state.show_claude_code {
        if let Some(usage) = data.claude_code.as_ref() {
            append_provider_alerts(
                &mut alerts,
                &mut state.notified_quota_windows,
                threshold,
                state.language,
                tray_icon::TrayIconKind::Claude,
                "claude",
                strings.claude_code_model,
                usage,
                strings,
            );
        }
    }
    if state.show_codex {
        if let Some(usage) = data.codex.as_ref() {
            append_provider_alerts(
                &mut alerts,
                &mut state.notified_quota_windows,
                threshold,
                state.language,
                tray_icon::TrayIconKind::Codex,
                "codex",
                strings.codex_model,
                usage,
                strings,
            );
        }
    }
    if state.show_antigravity {
        if let Some(usage) = data.antigravity.as_ref() {
            append_provider_alerts(
                &mut alerts,
                &mut state.notified_quota_windows,
                threshold,
                state.language,
                tray_icon::TrayIconKind::Antigravity,
                "antigravity",
                strings.antigravity_model,
                usage,
                strings,
            );
        }
    }
    alerts
}

#[allow(clippy::too_many_arguments)]
fn append_provider_alerts(
    alerts: &mut Vec<QuotaAlert>,
    notified: &mut BTreeSet<String>,
    threshold: u8,
    language: LanguageId,
    kind: tray_icon::TrayIconKind,
    provider_key: &str,
    provider_label: &str,
    usage: &crate::models::UsageData,
    strings: Strings,
) {
    append_quota_alert(
        alerts,
        notified,
        threshold,
        language,
        kind,
        provider_key,
        provider_label,
        UsageWindowKind::Session,
        strings.session_window,
        &usage.session,
        usage.observed_at,
        SystemTime::now(),
    );
    append_quota_alert(
        alerts,
        notified,
        threshold,
        language,
        kind,
        provider_key,
        provider_label,
        UsageWindowKind::Weekly,
        strings.weekly_window,
        &usage.weekly,
        usage.observed_at,
        SystemTime::now(),
    );
}

// Keep the observation time with each undated notification. A deadline
// received after sleep can belong to a different cycle even when the
// balance stayed low. Promote only thresholds still in the current window.
fn record_quota_alert(
    notified: &mut BTreeSet<String>,
    prefix: &str,
    deadline: Option<u64>,
    observed: u64,
    period: u64,
    trigger: Option<u8>,
) -> bool {
    let current = deadline.or_else(|| {
        notified.iter().find_map(|key| {
            let (reset, _) = key.strip_prefix(prefix)?.split_once(':')?;
            reset.parse::<u64>().ok().filter(|&t| t > observed)
        })
    });
    let mut pending = trigger;
    let mut promoted = Vec::new();
    notified.retain(|key| {
        let Some(suffix) = key.strip_prefix(prefix) else {
            return true;
        };
        let Some((stamp, threshold)) = suffix.split_once(':') else {
            return false;
        };
        let Ok(threshold) = threshold.parse::<u8>() else {
            return false;
        };
        let keep = if let Ok(reset) = stamp.parse::<u64>() {
            if Some(reset) != current {
                return false;
            }
            true
        } else {
            // Pre-migration "unknown" entries have no timestamp. Bind them
            // on the first compatible reading rather than notifying twice.
            let at = stamp
                .strip_prefix("unknown@")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(observed);
            if observed.saturating_sub(at) >= period
                || current
                    .is_some_and(|reset| reset.saturating_sub(at) > period + pace::RESET_JITTER)
            {
                return false;
            }
            if let Some(reset) = current {
                promoted.push(format!("{prefix}{reset}:{threshold}"));
                false
            } else if stamp == "unknown" {
                promoted.push(format!("{prefix}unknown@{at}:{threshold}"));
                false
            } else {
                true
            }
        };
        if pending == Some(threshold) {
            pending = None;
        }
        keep
    });
    notified.extend(promoted);
    let Some(threshold) = pending else {
        return false;
    };
    let stamp = current
        .map(|t| t.to_string())
        .unwrap_or_else(|| format!("unknown@{observed}"));
    notified.insert(format!("{prefix}{stamp}:{threshold}"))
}

#[allow(clippy::too_many_arguments)]
fn append_quota_alert(
    alerts: &mut Vec<QuotaAlert>,
    notified: &mut BTreeSet<String>,
    threshold: u8,
    language: LanguageId,
    kind: tray_icon::TrayIconKind,
    provider_key: &str,
    provider_label: &str,
    window: UsageWindowKind,
    window_label: &str,
    section: &crate::models::UsageSection,
    observed_at: SystemTime,
    now: SystemTime,
) {
    let Some(remaining) = section.remaining() else {
        return;
    };
    if section.resets_at.is_some_and(|deadline| deadline <= now) {
        return;
    }
    let period = window.period() as u64;
    let Ok(observed) = observed_at.duration_since(UNIX_EPOCH) else {
        return;
    };
    if now
        .duration_since(observed_at)
        .is_ok_and(|age| age.as_secs() >= period)
    {
        return;
    }
    let window_key = match window {
        UsageWindowKind::Session => "session",
        UsageWindowKind::Weekly => "weekly",
    };
    let prefix = format!("{provider_key}:{window_key}:");
    let deadline = section
        .resets_at
        .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
        .map(|value| value.as_secs());
    let remaining = remaining.round() as u8;
    let trigger = (threshold != 0 && remaining <= threshold).then_some(threshold);
    if !record_quota_alert(
        notified,
        &prefix,
        deadline,
        observed.as_secs(),
        period,
        trigger,
    ) {
        return;
    }

    let reset = format_precise_reset_time(section.resets_at);
    let (title, message) = if language == LanguageId::SimplifiedChinese {
        (
            format!("{provider_label} 额度提醒"),
            format!(
                "{window_label}额度仅剩 {remaining}%，重置时间：{}",
                reset.unwrap_or_else(|| "未知".to_string())
            ),
        )
    } else {
        (
            format!("{provider_label} quota alert"),
            format!(
                "{window_label} quota has {remaining}% remaining. Reset: {}",
                reset.unwrap_or_else(|| "unknown".to_string())
            ),
        )
    };
    alerts.push(QuotaAlert {
        kind,
        title,
        message,
    });
}

fn tray_icon_data_from_state() -> Option<tray_icon::TrayIconData> {
    let state = lock_state();
    match state.as_ref() {
        Some(s) if s.data.is_some() => {
            let mut services = Vec::new();
            let strings = s.language.strings();
            if s.show_claude_code {
                services.push(service_tooltip(
                    strings.claude_code_model,
                    &s.session_text,
                    &s.weekly_text,
                    s.show_session_window,
                    s.show_weekly_window,
                ));
            }
            if s.show_codex {
                services.push(service_tooltip(
                    strings.codex_model,
                    &s.codex_session_text,
                    &s.codex_weekly_text,
                    s.show_session_window,
                    s.show_weekly_window,
                ));
            }
            if let Some(b) = statistics::badge(s) {
                if !s.show_session_window && !s.show_weekly_window {
                    services.pop();
                }
                services.push(format!("Codex {} {}", s.language.stats().short, b.value));
            }
            if s.show_antigravity {
                services.push(service_tooltip(
                    strings.antigravity_model,
                    &s.antigravity_session_text,
                    &s.antigravity_weekly_text,
                    s.show_session_window,
                    s.show_weekly_window,
                ));
            }
            Some(tray_icon::TrayIconData {
                tooltip: if services.is_empty() {
                    strings.window_title.to_string()
                } else {
                    services.join("\n")
                },
            })
        }
        Some(s) => {
            let strings = s.language.strings();
            let tooltip = match (s.show_claude_code, s.show_codex, s.show_antigravity) {
                (false, true, false) => strings.codex_window_title,
                (false, false, true) => strings.antigravity_window_title,
                _ => strings.window_title,
            };
            Some(tray_icon::TrayIconData {
                tooltip: tooltip.to_string(),
            })
        }
        None => None,
    }
}

fn sync_tray_icons(hwnd: HWND) {
    let icon = tray_icon_data_from_state();
    tray_icon::sync(hwnd, icon.as_ref());
}

fn toggle_widget_visibility(hwnd: HWND) {
    hover::dismiss(hwnd);
    let new_visible = {
        let mut state = lock_state();
        if let Some(s) = state.as_mut() {
            s.widget_visible = !s.widget_visible;
            s.widget_visible
        } else {
            return;
        }
    };
    save_state_settings();
    unsafe {
        if new_visible {
            position_at_taskbar();
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            render_layered();
        } else {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

// EnumDisplayDevices supplies MONITOR\<PnP model>\<driver class>\<instance>.
// Reconnecting a panel can change the driver instance. Never infer a model
// from a GDI display number, a friendly name or a generic monitor placeholder.
fn monitor_model(id: &str) -> Option<&str> {
    let mut parts = id.split('\\');
    let (kind, model, class, instance) =
        (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    (kind.eq_ignore_ascii_case("MONITOR")
        && model.len() == 7
        && model.is_ascii()
        && model[..3].bytes().all(|b| b.is_ascii_alphabetic())
        && model[3..].bytes().all(|b| b.is_ascii_hexdigit())
        && !model.eq_ignore_ascii_case("Default")
        && !model.eq_ignore_ascii_case("PNP09FF")
        && class.eq_ignore_ascii_case("{4d36e96e-e325-11ce-bfc1-08002be10318}")
        && !instance.is_empty()
        && instance.bytes().all(|b| b.is_ascii_digit())
        && parts.next().is_none())
    .then_some(model)
}

// Once two panels share a model, unplugging one must not turn its sibling
// into a match. Remember this across watchdog relaunches until a new choice.
fn monitor_choice<'a>(
    ids: impl Iterator<Item = &'a str>,
    desired: &str,
    exact_only: bool,
) -> (Option<usize>, bool) {
    let model = monitor_model(desired);
    let mut exact = None;
    let mut duplicate_id = false;
    let mut by_model: Option<(usize, &str)> = None;
    let mut duplicate_model = false;
    let mut strict = exact_only;
    for (i, id) in ids.enumerate() {
        if id.eq_ignore_ascii_case(desired) {
            duplicate_id |= exact.replace(i).is_some();
        }
        if model
            .is_some_and(|m| monitor_model(id).is_some_and(|other| m.eq_ignore_ascii_case(other)))
        {
            // Transient overlapping taskbars may report the very same ID.
            // Defer that snapshot without permanently disabling recovery.
            if let Some((_, first)) = by_model {
                strict |= !first.eq_ignore_ascii_case(id);
                duplicate_model = true;
            } else {
                by_model = Some((i, id));
            }
        }
    }
    let selected = if duplicate_id {
        None
    } else if strict {
        exact
    } else {
        exact.or_else(|| by_model.filter(|_| !duplicate_model).map(|(i, _)| i))
    };
    (selected, strict)
}

fn preferred_taskbar(
    bars: &[native_interop::TaskbarWindow],
    desired: Option<&str>,
    exact_only: bool,
) -> (Option<usize>, bool) {
    match desired {
        Some(id) => monitor_choice(
            bars.iter().map(|bar| bar.monitor_id.as_str()),
            id,
            exact_only,
        ),
        None => (None, false),
    }
}

fn stable_target<T: Copy + Eq>(pending: &mut Option<T>, target: Option<T>) -> bool {
    let stable = target.is_some() && *pending == target;
    *pending = target;
    stable
}

fn attach_to_taskbar(
    hwnd: HWND,
    requested_monitor_id: Option<&str>,
    requested_index: usize,
) -> bool {
    let taskbars = native_interop::find_taskbars();
    if taskbars.is_empty() {
        diagnose::log("taskbar not found; using fallback popup window");
        return false;
    }

    let exact_only = lock_state().as_ref().is_some_and(|s| s.taskbar_exact_only);
    let (preferred, strict) = preferred_taskbar(&taskbars, requested_monitor_id, exact_only);
    let index = preferred.unwrap_or_else(|| requested_index.min(taskbars.len() - 1));
    let taskbar = taskbars[index].clone();
    if requested_monitor_id.is_some() && preferred.is_none() {
        diagnose::log(format!(
            "saved monitor identity unavailable; using temporary fallback index={index} id={}",
            taskbar.monitor_id
        ));
    }
    diagnose::log(format!(
        "taskbar selected index={index} count={} monitor_id={} display_name={} display_name_source={} device={} primary={} hwnd={:?} rect=({}, {}, {}, {})",
        taskbars.len(),
        taskbar.monitor_id,
        taskbar.display_name,
        taskbar.display_name_source,
        taskbar.device_name,
        taskbar.is_primary,
        taskbar.hwnd,
        taskbar.rect.left,
        taskbar.rect.top,
        taskbar.rect.right,
        taskbar.rect.bottom
    ));

    let old_hook = {
        let mut state = lock_state();
        state.as_mut().and_then(|s| s.win_event_hook.take())
    };
    if let Some(hook) = old_hook {
        native_interop::unhook_win_event(hook);
    }

    native_interop::embed_in_taskbar(hwnd, taskbar.hwnd);

    let tray_notify = native_interop::find_child_window(taskbar.hwnd, "TrayNotifyWnd");
    if tray_notify.is_some() {
        diagnose::log("TrayNotifyWnd found");
    } else {
        diagnose::log("TrayNotifyWnd not found");
    }

    let hook = tray_notify.and_then(|tray_hwnd| {
        let thread_id = native_interop::get_window_thread_id(tray_hwnd);
        native_interop::set_tray_event_hook(thread_id, on_tray_location_changed)
    });
    if hook.is_some() {
        diagnose::log("tray event hook installed");
    } else {
        diagnose::log("tray event hook could not be installed");
    }

    let mut state = lock_state();
    if let Some(s) = state.as_mut() {
        s.taskbar_hwnd = Some(taskbar.hwnd);
        s.tray_notify_hwnd = tray_notify;
        s.win_event_hook = hook;
        s.taskbar_index = index;
        if requested_monitor_id.is_none() {
            // A legacy index is migrated only after it resolves to an actual
            // monitor. A temporary fallback for a missing saved identity must
            // never replace the user's choice.
            s.taskbar_monitor_id = Some(taskbar.monitor_id.clone());
            s.taskbar_exact_only = preferred_taskbar(&taskbars, Some(&taskbar.monitor_id), false).1;
        } else {
            s.taskbar_exact_only = strict;
        }
        s.embedded = true;
    }
    true
}

fn taskbar_at_point(pt: POINT) -> Option<(usize, native_interop::TaskbarWindow)> {
    native_interop::find_taskbars()
        .into_iter()
        .enumerate()
        .find(|(_, taskbar)| {
            pt.x >= taskbar.rect.left
                && pt.x < taskbar.rect.right
                && pt.y >= taskbar.rect.top
                && pt.y < taskbar.rect.bottom
        })
}

fn tray_left_for_taskbar(taskbar_hwnd: HWND, taskbar_rect: RECT) -> i32 {
    let mut tray_left = taskbar_rect.right;
    if let Some(tray_hwnd) = native_interop::find_child_window(taskbar_hwnd, "TrayNotifyWnd") {
        if let Some(tray_rect) = native_interop::get_window_rect_safe(tray_hwnd) {
            tray_left = tray_rect.left;
        }
    }
    tray_left
}

fn clamp_offset_for_taskbar(taskbar_hwnd: HWND, taskbar_rect: RECT, offset: i32) -> i32 {
    let tray_left = tray_left_for_taskbar(taskbar_hwnd, taskbar_rect);
    let max_offset = (tray_left - taskbar_rect.left - total_widget_width()).max(0);
    offset.clamp(0, max_offset)
}

fn offset_for_drop_point(
    taskbar_hwnd: HWND,
    taskbar_rect: RECT,
    pt: POINT,
    drag_start_client_x: i32,
) -> i32 {
    let tray_left = tray_left_for_taskbar(taskbar_hwnd, taskbar_rect);
    let desired_left = pt.x - taskbar_rect.left - drag_start_client_x;
    let offset = tray_left - taskbar_rect.left - total_widget_width() - desired_left;
    clamp_offset_for_taskbar(taskbar_hwnd, taskbar_rect, offset)
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn update_check_interval() -> Duration {
    Duration::from_secs(24 * 60 * 60)
}

fn auto_update_check_due(last_update_check_unix: Option<u64>) -> bool {
    let Some(last_update_check_unix) = last_update_check_unix else {
        return true;
    };

    now_unix_secs().saturating_sub(last_update_check_unix) >= update_check_interval().as_secs()
}

fn schedule_auto_update_check(hwnd: HWND) {
    if !updater::UPDATES_ENABLED {
        return;
    }
    let delay_ms = {
        let state = lock_state();
        let Some(s) = state.as_ref() else {
            return;
        };

        if auto_update_check_due(s.last_update_check_unix) {
            None
        } else {
            let elapsed = now_unix_secs().saturating_sub(s.last_update_check_unix.unwrap_or(0));
            let remaining_secs = update_check_interval().as_secs().saturating_sub(elapsed);
            Some((remaining_secs.saturating_mul(1000)).min(u32::MAX as u64) as u32)
        }
    };

    unsafe {
        let _ = KillTimer(hwnd, TIMER_UPDATE_CHECK);
        if let Some(delay_ms) = delay_ms {
            SetTimer(hwnd, TIMER_UPDATE_CHECK, delay_ms.max(1), None);
        }
    }
}

fn refresh_usage_texts(state: &mut AppState) {
    let strings = state.language.strings();
    let show_remaining = state.language == LanguageId::SimplifiedChinese;
    let Some(data) = state.data.as_ref() else {
        return;
    };

    let error_label = |provider| {
        state
            .polling
            .error(provider)
            .map(|error| poll_error_display_label(error, state.language))
            .unwrap_or("--")
            .to_string()
    };
    if let Some(claude_code) = data.claude_code.as_ref() {
        state.session_text = poller::format_line(
            &claude_code.session,
            strings,
            show_remaining,
            poller::UsageWindowKind::Session,
        );
        state.weekly_text = poller::format_line(
            &claude_code.weekly,
            strings,
            show_remaining,
            poller::UsageWindowKind::Weekly,
        );
    } else if state.show_claude_code {
        state.session_text = error_label(Provider::Claude);
        state.weekly_text = state.session_text.clone();
    }

    if data.codex.is_some() {
        let snapshot = state.codex_snapshot(SystemTime::now());
        state.codex_session_text = poller::format_line(
            &snapshot.session.section,
            strings,
            show_remaining,
            poller::UsageWindowKind::Session,
        );
        state.codex_weekly_text = poller::format_line(
            &snapshot.weekly.section,
            strings,
            show_remaining,
            poller::UsageWindowKind::Weekly,
        );
    } else if state.show_codex {
        state.codex_session_text = error_label(Provider::Codex);
        state.codex_weekly_text = state.codex_session_text.clone();
    }

    if let Some(antigravity) = data.antigravity.as_ref() {
        state.antigravity_session_text = poller::format_line(
            &antigravity.session,
            strings,
            show_remaining,
            poller::UsageWindowKind::Session,
        );
        state.antigravity_weekly_text = poller::format_line(
            &antigravity.weekly,
            strings,
            show_remaining,
            poller::UsageWindowKind::Weekly,
        );
    } else if state.show_antigravity {
        state.antigravity_session_text = error_label(Provider::Antigravity);
        state.antigravity_weekly_text = state.antigravity_session_text.clone();
    }
}

fn set_window_title(hwnd: HWND, strings: Strings) {
    unsafe {
        let title = native_interop::wide_str(strings.window_title);
        let _ = SetWindowTextW(hwnd, PCWSTR::from_raw(title.as_ptr()));
    }
}

impl AppState {
    fn poll_config(&self) -> polling::Config {
        polling::Config {
            enabled: [
                self.show_claude_code,
                self.show_codex,
                self.show_antigravity,
            ],
            interval: Duration::from_millis(self.poll_interval_ms.max(POLL_1_MIN) as u64),
            allow_model_calls: self.allow_model_calls,
        }
    }

    fn codex_snapshot(&self, now: SystemTime) -> pace::Snapshot {
        if self.show_codex && self.data.as_ref().is_some_and(|data| data.codex.is_some()) {
            self.pace_snapshot.at(now, self.poll_interval_ms)
        } else {
            pace::Snapshot::default()
        }
    }
}

fn pace_details() -> (String, String) {
    let state = lock_state();
    let Some(s) = state.as_ref() else {
        return ("Codex Usage".into(), "--".into());
    };
    let strings = s.language.strings();
    let now = SystemTime::now();
    let mut details = s
        .codex_snapshot(now)
        .details(strings, now, format_precise_reset_time);
    if let Some(text) = statistics::details(s) {
        details.push_str("\n\n");
        details.push_str(&text);
    }
    (format!("Codex Usage — {}", strings.pace.menu), details)
}

fn show_info_message(hwnd: HWND, title: &str, message: &str) {
    unsafe {
        let title_wide = native_interop::wide_str(title);
        let message_wide = native_interop::wide_str(message);
        let _ = MessageBoxW(
            hwnd,
            PCWSTR::from_raw(message_wide.as_ptr()),
            PCWSTR::from_raw(title_wide.as_ptr()),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

fn show_error_message(hwnd: HWND, title: &str, message: &str) {
    unsafe {
        let title_wide = native_interop::wide_str(title);
        let message_wide = native_interop::wide_str(message);
        let _ = MessageBoxW(
            hwnd,
            PCWSTR::from_raw(message_wide.as_ptr()),
            PCWSTR::from_raw(title_wide.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}

fn show_update_prompt(hwnd: HWND, strings: Strings, release: &ReleaseDescriptor) -> bool {
    let message = strings
        .update_prompt_now
        .replace("{version}", &release.latest_version);

    unsafe {
        let title_wide = native_interop::wide_str(strings.update_available);
        let message_wide = native_interop::wide_str(&message);
        MessageBoxW(
            hwnd,
            PCWSTR::from_raw(message_wide.as_ptr()),
            PCWSTR::from_raw(title_wide.as_ptr()),
            MB_YESNO | MB_ICONQUESTION,
        ) == IDYES
    }
}

fn apply_language_to_state(state: &mut AppState, language_override: Option<LanguageId>) {
    state.language_override = language_override;
    state.language = localization::resolve_language(language_override);
    set_window_title(state.hwnd.to_hwnd(), state.language.strings());
    refresh_usage_texts(state);
}

fn update_language_change() -> bool {
    let mut state = lock_state();
    let Some(app_state) = state.as_mut() else {
        return false;
    };

    if app_state.language_override.is_some() {
        return false;
    }

    let new_language = localization::detect_system_language();
    if new_language == app_state.language {
        return false;
    }

    apply_language_to_state(app_state, None);
    true
}

fn version_action_label(
    strings: Strings,
    language: LanguageId,
    install_channel: InstallChannel,
    status: &UpdateStatus,
) -> String {
    let current = env!("CARGO_PKG_VERSION");
    match status {
        UpdateStatus::Idle => format!("v{current} - {}", strings.check_for_updates),
        UpdateStatus::Checking => format!("v{current} - {}", strings.checking_for_updates),
        UpdateStatus::Applying => format!("v{current} - {}", strings.applying_update),
        UpdateStatus::UpToDate => format!("v{current} - {}", strings.up_to_date_short),
        UpdateStatus::Available(release) => match install_channel {
            InstallChannel::Portable => {
                format!(
                    "v{current} - {} v{}",
                    strings.update_to, release.latest_version
                )
            }
            InstallChannel::Winget => format!(
                "v{current} - {} v{}",
                localization::update_via_winget(language),
                release.latest_version
            ),
        },
    }
}

fn begin_update_check(hwnd: HWND, interactive: bool) {
    if !updater::UPDATES_ENABLED {
        if interactive {
            show_info_message(hwnd, "Codex Usage", "このビルドでは自動更新を利用できません。\nAutomatic updates are unavailable in this build.");
        }
        return;
    }
    let send_hwnd = SendHwnd::from_hwnd(hwnd);
    let (strings, install_channel) = {
        let mut state = lock_state();
        let Some(app_state) = state.as_mut() else {
            return;
        };

        if matches!(
            app_state.update_status,
            UpdateStatus::Checking | UpdateStatus::Applying
        ) {
            if interactive {
                show_info_message(
                    hwnd,
                    app_state.language.strings().updates,
                    app_state.language.strings().update_in_progress,
                );
            }
            return;
        }

        app_state.update_status = UpdateStatus::Checking;
        (app_state.language.strings(), app_state.install_channel)
    };

    std::thread::spawn(move || {
        let hwnd = send_hwnd.to_hwnd();
        let checked_at = now_unix_secs();
        match updater::check_for_updates() {
            Ok(UpdateCheckResult::UpToDate) => {
                {
                    let mut state = lock_state();
                    if let Some(s) = state.as_mut() {
                        s.update_status = UpdateStatus::UpToDate;
                        s.last_update_check_unix = Some(checked_at);
                    }
                }
                save_state_settings();
                if interactive {
                    show_info_message(hwnd, strings.updates, strings.up_to_date);
                }
                unsafe {
                    let _ = PostMessageW(hwnd, WM_APP_UPDATE_CHECK_COMPLETE, WPARAM(0), LPARAM(0));
                }
            }
            Ok(UpdateCheckResult::Available(release)) => {
                {
                    let mut state = lock_state();
                    if let Some(s) = state.as_mut() {
                        s.update_status = UpdateStatus::Available(release.clone());
                        s.last_update_check_unix = Some(checked_at);
                    }
                }
                save_state_settings();
                if interactive && show_update_prompt(hwnd, strings, &release) {
                    match install_channel {
                        InstallChannel::Portable => begin_update_apply(hwnd, release),
                        InstallChannel::Winget => begin_winget_update(hwnd),
                    }
                }
                unsafe {
                    let _ = PostMessageW(hwnd, WM_APP_UPDATE_CHECK_COMPLETE, WPARAM(0), LPARAM(0));
                }
            }
            Err(error) => {
                {
                    let mut state = lock_state();
                    if let Some(s) = state.as_mut() {
                        s.update_status = UpdateStatus::Idle;
                        s.last_update_check_unix = Some(checked_at);
                    }
                }
                save_state_settings();
                if interactive {
                    let message = format!("{}.\n\n{}", strings.update_failed, error);
                    show_error_message(hwnd, strings.updates, &message);
                }
                unsafe {
                    let _ = PostMessageW(hwnd, WM_APP_UPDATE_CHECK_COMPLETE, WPARAM(0), LPARAM(0));
                }
            }
        }
    });
}

fn begin_update_apply(hwnd: HWND, release: ReleaseDescriptor) {
    let send_hwnd = SendHwnd::from_hwnd(hwnd);
    let strings = {
        let mut state = lock_state();
        let Some(app_state) = state.as_mut() else {
            return;
        };

        if matches!(
            app_state.update_status,
            UpdateStatus::Checking | UpdateStatus::Applying
        ) {
            show_info_message(
                hwnd,
                app_state.language.strings().updates,
                app_state.language.strings().update_in_progress,
            );
            return;
        }

        app_state.update_status = UpdateStatus::Applying;
        app_state.language.strings()
    };

    std::thread::spawn(move || {
        let hwnd = send_hwnd.to_hwnd();
        match updater::begin_self_update(&release) {
            Ok(()) => unsafe {
                let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
            },
            Err(error) => {
                {
                    let mut state = lock_state();
                    if let Some(s) = state.as_mut() {
                        s.update_status = UpdateStatus::Available(release);
                    }
                }
                let message = format!("{}.\n\n{}", strings.update_failed, error);
                show_error_message(hwnd, strings.updates, &message);
                unsafe {
                    let _ = PostMessageW(hwnd, WM_APP_UPDATE_CHECK_COMPLETE, WPARAM(0), LPARAM(0));
                }
            }
        }
    });
}

fn begin_winget_update(hwnd: HWND) {
    let strings = {
        let state = lock_state();
        state.as_ref().map(|s| s.language.strings())
    }
    .unwrap_or(LanguageId::English.strings());

    match updater::begin_winget_update() {
        Ok(()) => unsafe {
            let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
        },
        Err(error) => {
            let message = format!("{}.\n\n{}", strings.update_failed, error);
            show_error_message(hwnd, strings.updates, &message);
        }
    }
}

const STARTUP_REGISTRY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const STARTUP_REGISTRY_KEY: &str = "CodexUsage";
const LEGACY_STARTUP_REGISTRY_KEY: &str = "ClaudeCodeUsageMonitor";

/// Returns true only if the startup registry value points to this executable.
fn is_startup_enabled() -> bool {
    let Some(reg_value) = read_startup_value(STARTUP_REGISTRY_KEY) else {
        return false;
    };
    let Some(current_exe) = current_exe_path_string() else {
        return false;
    };
    reg_value.eq_ignore_ascii_case(&current_exe)
}

fn current_exe_path_string() -> Option<String> {
    unsafe {
        let mut exe_buf = [0u16; 260];
        let len = GetModuleFileNameW(None, &mut exe_buf) as usize;
        (len > 0).then(|| String::from_utf16_lossy(&exe_buf[..len]))
    }
}

fn read_startup_value(key: &str) -> Option<String> {
    unsafe {
        let path = native_interop::wide_str(STARTUP_REGISTRY_PATH);
        let key_name = native_interop::wide_str(key);

        let mut hkey = HKEY::default();
        let result = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR::from_raw(path.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        );
        if result.is_err() {
            return None;
        }

        // Query the size of the value
        let mut data_size: u32 = 0;
        let result = RegQueryValueExW(
            hkey,
            PCWSTR::from_raw(key_name.as_ptr()),
            None,
            None,
            None,
            Some(&mut data_size),
        );
        if result.is_err() || data_size == 0 {
            let _ = RegCloseKey(hkey);
            return None;
        }

        // Read the value
        let mut buf = vec![0u8; data_size as usize];
        let result = RegQueryValueExW(
            hkey,
            PCWSTR::from_raw(key_name.as_ptr()),
            None,
            None,
            Some(buf.as_mut_ptr()),
            Some(&mut data_size),
        );
        let _ = RegCloseKey(hkey);
        if result.is_err() {
            return None;
        }

        // Convert the registry value (UTF-16) to a string
        let wide_slice =
            std::slice::from_raw_parts(buf.as_ptr() as *const u16, data_size as usize / 2);
        Some(
            String::from_utf16_lossy(wide_slice)
                .trim_end_matches('\0')
                .to_string(),
        )
    }
}

fn delete_startup_value(key: &str) {
    unsafe {
        let path = native_interop::wide_str(STARTUP_REGISTRY_PATH);
        let key_name = native_interop::wide_str(key);
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR::from_raw(path.as_ptr()),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        )
        .is_ok()
        {
            let _ = RegDeleteValueW(hkey, PCWSTR::from_raw(key_name.as_ptr()));
            let _ = RegCloseKey(hkey);
        }
    }
}

fn migrate_legacy_startup_entry() {
    let legacy_exists = read_startup_value(LEGACY_STARTUP_REGISTRY_KEY).is_some();
    let current_exists = read_startup_value(STARTUP_REGISTRY_KEY).is_some();
    if !legacy_exists {
        return;
    }

    if should_write_migrated_startup(legacy_exists, current_exists) {
        set_startup_enabled(true);
    }

    if read_startup_value(STARTUP_REGISTRY_KEY).is_some() {
        delete_startup_value(LEGACY_STARTUP_REGISTRY_KEY);
        diagnose::log("migrated legacy startup registry entry to CodexUsage");
    }
}

fn should_write_migrated_startup(legacy_exists: bool, current_exists: bool) -> bool {
    legacy_exists && !current_exists
}

fn set_startup_enabled(enable: bool) {
    unsafe {
        let path = native_interop::wide_str(STARTUP_REGISTRY_PATH);

        let mut hkey = HKEY::default();
        let result = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR::from_raw(path.as_ptr()),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        );
        if result.is_err() {
            return;
        }

        let key_name = native_interop::wide_str(STARTUP_REGISTRY_KEY);

        if enable {
            let mut exe_buf = [0u16; 260];
            let len = GetModuleFileNameW(None, &mut exe_buf) as usize;
            if len > 0 {
                // Write the wide string including null terminator
                let byte_len = ((len + 1) * 2) as u32;
                let _ = RegSetValueExW(
                    hkey,
                    PCWSTR::from_raw(key_name.as_ptr()),
                    0,
                    REG_SZ,
                    Some(std::slice::from_raw_parts(
                        exe_buf.as_ptr() as *const u8,
                        byte_len as usize,
                    )),
                );
            }
        } else {
            let _ = RegDeleteValueW(hkey, PCWSTR::from_raw(key_name.as_ptr()));
            let legacy_key_name = native_interop::wide_str(LEGACY_STARTUP_REGISTRY_KEY);
            let _ = RegDeleteValueW(hkey, PCWSTR::from_raw(legacy_key_name.as_ptr()));
        }

        let _ = RegCloseKey(hkey);
    }
}

// Dimensions matching the C# version
const SEGMENT_W: i32 = 10;
const SEGMENT_H: i32 = 13;
const SEGMENT_GAP: i32 = 1;
const SEGMENT_COUNT: i32 = 10;

const LEFT_DIVIDER_W: i32 = 34; // Service logo also serves as the drag handle.
const DIVIDER_RIGHT_MARGIN: i32 = 10;
const LABEL_WIDTH: i32 = 18;
const LABEL_RIGHT_MARGIN: i32 = 10;
const BAR_RIGHT_MARGIN: i32 = 4;
const TEXT_WIDTH: i32 = 100;
const SIMPLIFIED_CHINESE_LABEL_WIDTH: i32 = 20;
const SIMPLIFIED_CHINESE_TEXT_WIDTH: i32 = 126;
const MODEL_RIGHT_MARGIN: i32 = 3;
const RIGHT_MARGIN: i32 = 1;
const WIDGET_HEIGHT: i32 = 46;

fn is_drag_handle_point(client_x: i32, client_y: i32) -> bool {
    let divider_h = sc(25);
    let divider_top = (sc(WIDGET_HEIGHT) - divider_h) / 2;
    client_x >= 0
        && client_x < sc(LEFT_DIVIDER_W)
        && client_y >= divider_top
        && client_y < divider_top + divider_h
}

fn cursor_is_on_drag_handle(hwnd: HWND) -> bool {
    unsafe {
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_err() || !ScreenToClient(hwnd, &mut pt).as_bool() {
            return false;
        }
        is_drag_handle_point(pt.x, pt.y)
    }
}

fn active_model_count(show_claude_code: bool, show_codex: bool, show_antigravity: bool) -> i32 {
    (show_claude_code as i32 + show_codex as i32 + show_antigravity as i32).max(1)
}

fn row_bar_segment_count(active_models: i32) -> i32 {
    match active_models {
        1 => SEGMENT_COUNT,
        2 => 5,
        _ => 4,
    }
}

fn usage_layout_widths(language: LanguageId) -> (i32, i32) {
    if language == LanguageId::SimplifiedChinese {
        (
            SIMPLIFIED_CHINESE_LABEL_WIDTH,
            SIMPLIFIED_CHINESE_TEXT_WIDTH,
        )
    } else {
        (LABEL_WIDTH, TEXT_WIDTH)
    }
}

fn usage_percent_for_display(_language: LanguageId, used_percentage: Option<f64>) -> f64 {
    used_percentage
        .map(poller::remaining_percentage)
        .unwrap_or_default()
}

fn total_widget_width_for(active_models: i32, language: LanguageId) -> i32 {
    let bar_segments = row_bar_segment_count(active_models);
    let (label_width, text_width) = usage_layout_widths(language);
    let model_width = (sc(SEGMENT_W) + sc(SEGMENT_GAP)) * bar_segments - sc(SEGMENT_GAP)
        + sc(BAR_RIGHT_MARGIN)
        + sc(text_width);

    sc(LEFT_DIVIDER_W)
        + sc(DIVIDER_RIGHT_MARGIN)
        + sc(label_width)
        + sc(LABEL_RIGHT_MARGIN)
        + model_width * active_models
        + sc(MODEL_RIGHT_MARGIN) * (active_models - 1)
        + sc(RIGHT_MARGIN)
}

fn total_widget_width_for_state(state: &AppState) -> i32 {
    total_widget_width_for(
        active_model_count(
            state.show_claude_code,
            state.show_codex,
            state.show_antigravity,
        ),
        state.language,
    ) + statistics::extra_width(
        state.show_codex,
        state.show_session_window,
        state.show_weekly_window,
        state.statistics.options.show_efficiency,
    )
}

fn total_widget_width() -> i32 {
    lock_state()
        .as_ref()
        .map(total_widget_width_for_state)
        .unwrap_or_else(|| total_widget_width_for(1, LanguageId::English))
}

fn claude_accent_color() -> Color {
    Color::from_hex("#D97757")
}

fn codex_pace_color(level: pace::Level, is_dark: bool) -> Option<Color> {
    let (dark, light) = match level {
        pace::Level::Normal => return None,
        pace::Level::Pending => ("#ACACAC", "#606060"),
        pace::Level::Surplus => ("#61BBFF", "#0052B5"),
        pace::Level::Caution => ("#F2CC60", "#886200"),
        pace::Level::Warning => ("#FF8585", "#B42318"),
    };
    Some(Color::from_hex(if is_dark { dark } else { light }))
}

fn codex_accent_color(is_dark: bool) -> Color {
    if is_dark {
        Color::from_hex("#F5F5F5")
    } else {
        Color::from_hex("#1F1F1F")
    }
}

fn antigravity_accent_color() -> Color {
    Color::from_hex("#4285F4")
}

fn claude_usage_text_color(is_dark: bool) -> Color {
    if is_dark {
        Color::from_hex("#F09A7A")
    } else {
        Color::from_hex("#A94F32")
    }
}

fn codex_usage_text_color(is_dark: bool) -> Color {
    if is_dark {
        Color::from_hex("#F5F5F5")
    } else {
        Color::from_hex("#1F1F1F")
    }
}

fn antigravity_usage_text_color(is_dark: bool) -> Color {
    if is_dark {
        Color::from_hex("#8AB4F8")
    } else {
        Color::from_hex("#1967D2")
    }
}

pub fn run() {
    // Enable Per-Monitor DPI Awareness V2 for crisp rendering at any scale factor
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CURRENT_DPI.store(GetDpiForSystem(), Ordering::Relaxed);
    }
    diagnose::log("window::run started");

    // Single-instance guard: silently exit if another instance is running.
    // Exception: when relaunched after an explorer restart (ENV_RELAUNCH set),
    // wait for the previous instance to release the mutex, then take over.
    let is_relaunch = std::env::var(ENV_RELAUNCH).is_ok();
    // Keep the opt-in font experiment runnable beside the normal instance so
    // the prototype can be visually compared without replacing the user's
    // running application.
    let mutex_name = native_interop::wide_str(if gdiplus_text_enabled() {
        "Global\\CodexUsageFontTest"
    } else {
        "Global\\CodexUsage"
    });
    let _mutex = unsafe {
        let handle = CreateMutexW(None, true, PCWSTR::from_raw(mutex_name.as_ptr()));
        match handle {
            Ok(h) => {
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    if is_relaunch {
                        diagnose::log("relaunch: waiting for previous instance to exit");
                        let wait_result = WaitForSingleObject(h, 10_000);
                        if wait_result != WAIT_OBJECT_0 && wait_result != WAIT_ABANDONED {
                            diagnose::log(format!(
                                "startup aborted: previous instance did not exit cleanly ({wait_result:?})"
                            ));
                            return;
                        }
                    } else {
                        diagnose::log("startup aborted: another instance is already running");
                        return;
                    }
                }
                h
            }
            Err(error) => {
                diagnose::log_error(
                    "startup aborted: unable to create single-instance mutex",
                    error,
                );
                return;
            }
        }
    };

    migrate_legacy_startup_entry();

    let class_name = native_interop::wide_str("CodexUsage");

    unsafe {
        let hinstance = GetModuleHandleW(PCWSTR::null()).unwrap();
        let (large_icon, small_icon) = load_embedded_app_icons();

        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: HINSTANCE(hinstance.0),
            hIcon: large_icon,
            hIconSm: small_icon,
            hCursor: LoadCursorW(HINSTANCE::default(), IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH(std::ptr::null_mut()),
            lpszClassName: PCWSTR::from_raw(class_name.as_ptr()),
            ..Default::default()
        };

        let atom = RegisterClassExW(&wc);
        if atom == 0 {
            diagnose::log("RegisterClassExW returned 0");
        }

        let settings = load_settings();
        let language_override = settings.language.as_deref().and_then(LanguageId::from_code);
        let language = localization::resolve_language(language_override);
        let install_channel = updater::current_install_channel();

        // Create as layered popup (will be reparented into taskbar)
        let title = native_interop::wide_str(language.strings().window_title);
        let initial_model_count = active_model_count(
            settings.show_claude_code,
            settings.show_codex,
            settings.show_antigravity,
        );
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_NOACTIVATE,
            PCWSTR::from_raw(class_name.as_ptr()),
            PCWSTR::from_raw(title.as_ptr()),
            WS_POPUP,
            0,
            0,
            total_widget_width_for(initial_model_count, language)
                + statistics::extra_width(
                    settings.show_codex,
                    settings.show_session_window,
                    settings.show_weekly_window,
                    settings.statistics.show_efficiency,
                ),
            sc(WIDGET_HEIGHT),
            HWND::default(),
            HMENU::default(),
            hinstance,
            None,
        )
        .unwrap();

        if !large_icon.is_invalid() {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                WPARAM(ICON_BIG as usize),
                LPARAM(large_icon.0 as isize),
            );
        }
        if !small_icon.is_invalid() {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                WPARAM(ICON_SMALL as usize),
                LPARAM(small_icon.0 as isize),
            );
        }

        diagnose::log(format!("main window created hwnd={:?}", hwnd));

        let is_dark = theme::is_dark_mode();
        let mut embedded = false;

        {
            let mut state = lock_state();
            *state = Some(AppState {
                hwnd: SendHwnd::from_hwnd(hwnd),
                taskbar_hwnd: None,
                tray_notify_hwnd: None,
                win_event_hook: None,
                is_dark,
                embedded: false,
                language_override,
                language,
                install_channel,
                session_percent: None,
                session_text: "--".to_string(),
                weekly_percent: None,
                weekly_text: "--".to_string(),
                codex_session_text: "--".to_string(),
                codex_weekly_text: "--".to_string(),
                antigravity_session_percent: None,
                antigravity_session_text: "--".to_string(),
                antigravity_weekly_percent: None,
                antigravity_weekly_text: "--".to_string(),
                claude_code_available: false,
                show_claude_code: settings.show_claude_code,
                show_codex: settings.show_codex,
                show_antigravity: settings.show_antigravity,
                show_session_window: settings.show_session_window,
                show_weekly_window: settings.show_weekly_window,
                alert_threshold_percent: settings.alert_threshold_percent,
                notified_quota_windows: settings.notified_quota_windows.into_iter().collect(),
                codex_alert_account: settings.codex_alert_account,
                data: None,
                pace_snapshot: pace::Snapshot::default(),
                poll_interval_ms: settings.poll_interval_ms,
                allow_model_calls: settings.allow_model_calls,
                polling: polling::Controller::with_history(pace::History::load()),
                statistics: statistics::Statistics::new(settings.statistics),
                update_status: UpdateStatus::Idle,
                last_update_check_unix: settings.last_update_check_unix,
                taskbar_index: settings.taskbar_index,
                taskbar_monitor_id: settings.taskbar_monitor_id.clone(),
                taskbar_exact_only: settings.taskbar_exact_only,
                tray_offset: settings.tray_offset,
                dragging: false,
                drag_start_mouse_x: 0,
                drag_start_client_x: 0,
                drag_start_offset: 0,
                widget_visible: settings.widget_visible,
            });
        }

        if settings.statistics.enabled {
            if let Some(s) = lock_state().as_mut() {
                s.statistics.launch(hwnd, None);
            }
        }

        // Try to embed in taskbar
        if attach_to_taskbar(
            hwnd,
            settings.taskbar_monitor_id.as_deref(),
            settings.taskbar_index,
        ) {
            embedded = true;
            // This persists a legacy-index migration, but a missing saved
            // identity remains unchanged during temporary fallback.
            save_state_settings();
        }

        // If not embedded, fall back to topmost popup with SetLayeredWindowAttributes
        if !embedded {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }

        // Register system tray icon(s)
        sync_tray_icons(hwnd);

        // Position and show (only if widget_visible preference is true)
        position_at_taskbar();
        if settings.widget_visible {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        diagnose::log("window shown");

        // Initial render via UpdateLayeredWindow (for embedded) or InvalidateRect (fallback)
        render_layered();

        // Watch for explorer.exe restarts so we can re-embed and re-add the tray
        // icon (the shell discards tray registrations when it restarts). This
        // runs on a dedicated thread, NOT a window timer: once explorer destroys
        // the taskbar, our embedded child window stops receiving all messages
        // (WM_TIMER included), so a timer would never fire again.
        spawn_taskbar_watchdog();

        request_poll(hwnd, Trigger::Startup);

        schedule_auto_update_check(hwnd);
        let should_check_updates = {
            let state = lock_state();
            state
                .as_ref()
                .map(|s| auto_update_check_due(s.last_update_check_unix))
                .unwrap_or(false)
        };
        if should_check_updates {
            begin_update_check(hwnd, false);
        }

        // Initial theme check
        check_theme_change();

        // Message loop
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Render widget content and push to the layered window via UpdateLayeredWindow.
/// Renders fully opaque with the actual taskbar background colour so that
/// ClearType sub-pixel font rendering can be used for crisp, OS-native text.
fn render_layered() {
    refresh_dpi();
    let (
        hwnd_val,
        is_dark,
        embedded,
        language,
        strings,
        session_pct,
        session_text,
        weekly_pct,
        weekly_text,
        snapshot,
        codex_session_text,
        codex_weekly_text,
        antigravity_session_pct,
        antigravity_session_text,
        antigravity_weekly_pct,
        antigravity_weekly_text,
        show_claude_code,
        show_codex,
        show_antigravity,
        show_session_window,
        show_weekly_window,
        efficiency,
    ) = {
        let state = lock_state();
        match state.as_ref() {
            Some(s) => (
                s.hwnd,
                s.is_dark,
                s.embedded,
                s.language,
                s.language.strings(),
                s.session_percent,
                s.session_text.clone(),
                s.weekly_percent,
                s.weekly_text.clone(),
                s.codex_snapshot(SystemTime::now()),
                s.codex_session_text.clone(),
                s.codex_weekly_text.clone(),
                s.antigravity_session_percent,
                s.antigravity_session_text.clone(),
                s.antigravity_weekly_percent,
                s.antigravity_weekly_text.clone(),
                s.show_claude_code,
                s.show_codex,
                s.show_antigravity,
                s.show_session_window,
                s.show_weekly_window,
                statistics::badge(s),
            ),
            None => return,
        }
    };

    let hwnd = hwnd_val.to_hwnd();

    // For non-embedded fallback, just invalidate and let WM_PAINT handle it
    if !embedded {
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
        return;
    }

    let width = total_widget_width();
    let height = sc(WIDGET_HEIGHT);

    let accent = claude_accent_color();
    let codex_accent = codex_accent_color(is_dark);
    let antigravity_accent = antigravity_accent_color();
    let track = if is_dark {
        Color::from_hex("#444444")
    } else {
        Color::from_hex("#AAAAAA")
    };
    let text_color = if is_dark {
        Color::from_hex("#F5F5F5")
    } else {
        Color::from_hex("#404040")
    };
    let bg_color = if is_dark {
        Color::from_hex("#1C1C1C")
    } else {
        Color::from_hex("#F3F3F3")
    };

    unsafe {
        let screen_dc = GetDC(hwnd);

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0, // BI_RGB
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let mem_dc = CreateCompatibleDC(screen_dc);
        let dib =
            CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap_or_default();

        if dib.is_invalid() || bits.is_null() {
            let _ = DeleteDC(mem_dc);
            ReleaseDC(hwnd, screen_dc);
            return;
        }

        let old_bmp = SelectObject(mem_dc, dib);
        let pixel_count = (width * height) as usize;

        // Render once with the actual taskbar background colour.
        // Using an opaque background lets us use CLEARTYPE_QUALITY for
        // sub-pixel font rendering that matches the rest of the OS.
        paint_content(
            mem_dc,
            width,
            height,
            is_dark,
            &bg_color,
            &text_color,
            &accent,
            &track,
            language,
            strings,
            session_pct,
            &session_text,
            weekly_pct,
            &weekly_text,
            snapshot,
            &codex_session_text,
            &codex_weekly_text,
            antigravity_session_pct,
            &antigravity_session_text,
            antigravity_weekly_pct,
            &antigravity_weekly_text,
            show_claude_code,
            show_codex,
            show_antigravity,
            show_session_window,
            show_weekly_window,
            efficiency.as_ref(),
            &codex_accent,
            &antigravity_accent,
        );

        // Background pixels → alpha 1 (nearly invisible but still hittable for right-click).
        // Content pixels → fully opaque (preserves ClearType sub-pixel rendering).
        let bg_bgr = bg_color.to_colorref();
        let pixel_data = std::slice::from_raw_parts_mut(bits as *mut u32, pixel_count);
        for px in pixel_data.iter_mut() {
            let rgb = *px & 0x00FFFFFF;
            if rgb == bg_bgr {
                *px = 0x01000000;
            } else {
                *px = rgb | 0xFF000000;
            }
        }

        // Push to window via UpdateLayeredWindow
        let pt_src = POINT { x: 0, y: 0 };
        let sz = SIZE {
            cx: width,
            cy: height,
        };
        let blend = BLENDFUNCTION {
            BlendOp: 0, // AC_SRC_OVER
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: 1, // AC_SRC_ALPHA
        };

        let _ = UpdateLayeredWindow(
            hwnd,
            screen_dc,
            None,
            Some(&sz),
            mem_dc,
            Some(&pt_src),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );

        // Cleanup
        SelectObject(mem_dc, old_bmp);
        let _ = DeleteObject(dib);
        let _ = DeleteDC(mem_dc);
        ReleaseDC(hwnd, screen_dc);
    }
}

static GDIPLUS_READY: OnceLock<bool> = OnceLock::new();
static LOGGED_FONT_FAMILIES: OnceLock<Mutex<BTreeSet<String>>> = OnceLock::new();
static ICON_LOAD_LOGGED: OnceLock<bool> = OnceLock::new();

fn contains_cjk_text(text: &str) -> bool {
    text.chars().any(|character| {
        matches!(
            character as u32,
            0x3000..=0x30FF
                | 0x3400..=0x4DBF
                | 0x4E00..=0x9FFF
                | 0xAC00..=0xD7AF
                | 0xF900..=0xFAFF
        )
    })
}

fn font_family_candidates(text: &str) -> &'static [&'static str] {
    if contains_cjk_text(text) {
        &["Yu Gothic UI", "Meiryo UI", "Segoe UI"]
    } else {
        &["Segoe UI Variable", "Segoe UI"]
    }
}

fn gdiplus_text_enabled() -> bool {
    std::env::var("CODEX_USAGE_TEXT_RENDERER")
        .map(|value| value.eq_ignore_ascii_case("gdiplus"))
        .unwrap_or(false)
}

fn gdiplus_ready() -> bool {
    *GDIPLUS_READY.get_or_init(|| unsafe {
        let mut input = GdiplusStartupInput::default();
        input.GdiplusVersion = 1;
        let mut token = 0usize;
        let ready = GdiplusStartup(&mut token, &input, std::ptr::null_mut()).0 == 0;
        diagnose::log(if ready {
            "font test renderer initialized: GDI+ AntiAliasGridFit"
        } else {
            "font test renderer unavailable: GDI+ startup failed"
        });
        ready
    })
}

/// Draw one widget text run with the opt-in GDI+ anti-aliased experiment.
/// Returning false keeps the existing GDI DrawTextW path as the fallback.
fn draw_widget_text(
    hdc: HDC,
    text: &str,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    color: Color,
) -> bool {
    if !gdiplus_text_enabled() || !gdiplus_ready() {
        return false;
    }

    unsafe {
        let mut graphics: *mut GpGraphics = std::ptr::null_mut();
        if GdipCreateFromHDC(hdc, &mut graphics).0 != 0 {
            return false;
        }
        let mut family: *mut GpFontFamily = std::ptr::null_mut();
        let selected_family = font_family_candidates(text).iter().find(|family_name| {
            let family_name_wide = native_interop::wide_str(family_name);
            GdipCreateFontFamilyFromName(
                PCWSTR::from_raw(family_name_wide.as_ptr()),
                std::ptr::null_mut(),
                &mut family,
            )
            .0 == 0
        });
        let Some(selected_family) = selected_family else {
            let _ = GdipDeleteGraphics(graphics);
            return false;
        };
        let logged_families = LOGGED_FONT_FAMILIES.get_or_init(|| Mutex::new(BTreeSet::new()));
        let mut logged_families = logged_families
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if logged_families.insert((*selected_family).to_string()) {
            diagnose::log(format!(
                "font test family selected: {} cjk={}",
                selected_family,
                contains_cjk_text(text)
            ));
        }

        let mut font: *mut GpFont = std::ptr::null_mut();
        if GdipCreateFont(
            family,
            sc(12) as f32,
            FontStyleRegular.0,
            UnitPixel,
            &mut font,
        )
        .0 != 0
        {
            let _ = GdipDeleteFontFamily(family);
            let _ = GdipDeleteGraphics(graphics);
            return false;
        }

        let mut brush: *mut GpSolidFill = std::ptr::null_mut();
        let argb =
            0xFF00_0000u32 | ((color.r as u32) << 16) | ((color.g as u32) << 8) | color.b as u32;
        if GdipCreateSolidFill(argb, &mut brush).0 != 0 {
            let _ = GdipDeleteFont(font);
            let _ = GdipDeleteFontFamily(family);
            let _ = GdipDeleteGraphics(graphics);
            return false;
        }

        let mut format: *mut GpStringFormat = std::ptr::null_mut();
        if GdipCreateStringFormat(StringFormatFlagsNoWrap.0, 0, &mut format).0 != 0 {
            let _ = GdipDeleteBrush(brush as *mut GpBrush);
            let _ = GdipDeleteFont(font);
            let _ = GdipDeleteFontFamily(family);
            let _ = GdipDeleteGraphics(graphics);
            return false;
        }

        let _ = GdipSetStringFormatAlign(format, StringAlignmentNear);
        let _ = GdipSetStringFormatLineAlign(format, StringAlignmentCenter);
        let _ = GdipSetTextRenderingHint(graphics, TextRenderingHintAntiAliasGridFit);
        let text_wide = native_interop::wide_str(text);
        let rect = RectF {
            X: x as f32,
            Y: y as f32,
            Width: width as f32,
            Height: height as f32,
        };
        let status = GdipDrawString(
            graphics,
            PCWSTR::from_raw(text_wide.as_ptr()),
            text.encode_utf16().count() as i32,
            font,
            &rect,
            format,
            brush as *const GpBrush,
        );

        let _ = GdipDeleteStringFormat(format);
        let _ = GdipDeleteBrush(brush as *mut GpBrush);
        let _ = GdipDeleteFont(font);
        let _ = GdipDeleteFontFamily(family);
        let _ = GdipDeleteGraphics(graphics);
        status.0 == 0
    }
}

/// Paint all widget content onto a DC with a given background color.
fn paint_content(
    hdc: HDC,
    width: i32,
    height: i32,
    is_dark: bool,
    bg: &Color,
    text_color: &Color,
    accent: &Color,
    track: &Color,
    language: LanguageId,
    strings: Strings,
    session_pct: Option<f64>,
    session_text: &str,
    weekly_pct: Option<f64>,
    weekly_text: &str,
    snapshot: pace::Snapshot,
    codex_session_text: &str,
    codex_weekly_text: &str,
    antigravity_session_pct: Option<f64>,
    antigravity_session_text: &str,
    antigravity_weekly_pct: Option<f64>,
    antigravity_weekly_text: &str,
    show_claude_code: bool,
    show_codex: bool,
    show_antigravity: bool,
    show_session_window: bool,
    show_weekly_window: bool,
    efficiency: Option<&statistics::Badge>,
    codex_accent: &Color,
    antigravity_accent: &Color,
) {
    let session_level = snapshot.session.level;
    let weekly_level = snapshot.weekly.level;
    unsafe {
        let session_pct = usage_percent_for_display(language, session_pct);
        let weekly_pct = usage_percent_for_display(language, weekly_pct);
        let codex_session_pct = snapshot.session.section.remaining().unwrap_or_default();
        let codex_weekly_pct = snapshot.weekly.section.remaining().unwrap_or_default();
        let antigravity_session_pct = usage_percent_for_display(language, antigravity_session_pct);
        let antigravity_weekly_pct = usage_percent_for_display(language, antigravity_weekly_pct);
        let (label_width, text_width) = usage_layout_widths(language);

        let client_rect = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };

        let bg_brush = CreateSolidBrush(COLORREF(bg.to_colorref()));
        FillRect(hdc, &client_rect, bg_brush);
        let _ = DeleteObject(bg_brush);

        // Single-image ICO assets: the PNG icon resource follows the 22-byte header.
        let icon_bytes: &[u8] = if is_dark {
            include_bytes!("icons/chatgpt-blossom-white.ico")
        } else {
            include_bytes!("icons/chatgpt-blossom-dark.ico")
        };
        let icon_size = sc(28);
        if let Ok(icon) = CreateIconFromResourceEx(
            &icon_bytes[22..],
            true,
            0x00030000,
            icon_size,
            icon_size,
            LR_DEFAULTCOLOR,
        ) {
            let _ = DrawIconEx(
                hdc,
                sc(3),
                (height - icon_size) / 2,
                icon,
                icon_size,
                icon_size,
                0,
                HBRUSH::default(),
                DI_NORMAL,
            );
            if ICON_LOAD_LOGGED.set(true).is_ok() {
                diagnose::log("ChatGPT Blossom taskbar icon loaded");
            }
            let _ = DestroyIcon(icon);
        } else if ICON_LOAD_LOGGED.set(false).is_ok() {
            diagnose::log("ChatGPT Blossom taskbar icon failed to load");
        }

        let content_x = sc(LEFT_DIVIDER_W) + sc(DIVIDER_RIGHT_MARGIN);
        let row2_y = height - sc(5) - sc(SEGMENT_H);
        let row1_y = row2_y - sc(10) - sc(SEGMENT_H);
        let single_row_y = (height - sc(SEGMENT_H)) / 2;

        let _ = SetBkMode(hdc, TRANSPARENT);
        let _ = SetTextColor(hdc, COLORREF(text_color.to_colorref()));

        let font_name = native_interop::wide_str("Yu Gothic UI");
        let font = CreateFontW(
            sc(-12),
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_TT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            CLEARTYPE_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            PCWSTR::from_raw(font_name.as_ptr()),
        );
        let old_font = SelectObject(hdc, font);

        if show_session_window {
            draw_row(
                hdc,
                content_x,
                if show_weekly_window || efficiency.is_some() {
                    row1_y
                } else {
                    single_row_y
                },
                is_dark,
                text_color,
                strings.session_window,
                session_pct,
                session_text,
                codex_session_pct,
                if snapshot.session.basis == pace::Basis::Expired {
                    "--"
                } else {
                    codex_session_text
                },
                session_level,
                antigravity_session_pct,
                antigravity_session_text,
                show_claude_code,
                show_codex,
                show_antigravity,
                accent,
                codex_accent,
                antigravity_accent,
                track,
                label_width,
                text_width,
            );
        }
        if show_weekly_window {
            draw_row(
                hdc,
                content_x,
                if show_session_window {
                    row2_y
                } else if efficiency.is_some() {
                    row1_y
                } else {
                    single_row_y
                },
                is_dark,
                text_color,
                strings.weekly_window,
                weekly_pct,
                weekly_text,
                codex_weekly_pct,
                if snapshot.weekly.basis == pace::Basis::Expired {
                    "--"
                } else {
                    codex_weekly_text
                },
                weekly_level,
                antigravity_weekly_pct,
                antigravity_weekly_text,
                show_claude_code,
                show_codex,
                show_antigravity,
                accent,
                codex_accent,
                antigravity_accent,
                track,
                label_width,
                text_width,
            );
        }

        if let Some(badge) = efficiency {
            statistics::paint_badge(
                hdc,
                width,
                content_x,
                row1_y,
                row2_y,
                single_row_y,
                show_session_window,
                show_weekly_window,
                language,
                badge,
                *text_color,
            );
        }
        SelectObject(hdc, old_font);
        let _ = DeleteObject(font);
    }
}

fn poll_error_display_label(error: poller::PollError, language: LanguageId) -> &'static str {
    match error {
        poller::PollError::AuthRequired
        | poller::PollError::NoCredentials
        | poller::PollError::TokenExpired => "!",
        poller::PollError::NetworkUnavailable => {
            if language == LanguageId::SimplifiedChinese {
                "网络"
            } else {
                "NET"
            }
        }
        poller::PollError::RateLimited => {
            if language == LanguageId::SimplifiedChinese {
                "限流"
            } else {
                "429"
            }
        }
        poller::PollError::ServerError => {
            if language == LanguageId::SimplifiedChinese {
                "服务"
            } else {
                "5XX"
            }
        }
        poller::PollError::NoWindows => "--",
        poller::PollError::RequestFailed => {
            if language == LanguageId::SimplifiedChinese {
                "错误"
            } else {
                "ERR"
            }
        }
    }
}

fn arm_poll_timer(hwnd: HWND) {
    let delay = {
        let state = lock_state();
        state
            .as_ref()
            .and_then(|s| s.polling.next_delay(s.poll_config(), Clock::now()))
    };
    unsafe {
        let _ = KillTimer(hwnd, TIMER_POLL);
        if let Some(delay) = delay {
            SetTimer(
                hwnd,
                TIMER_POLL,
                delay.as_millis().clamp(50, u32::MAX as u128) as u32,
                None,
            );
        }
    }
}

fn request_poll(hwnd: HWND, trigger: Trigger) {
    let (batch, check_after_poll) = {
        let mut state = lock_state();
        let Some(s) = state.as_mut() else { return };
        (
            s.polling.begin(s.poll_config(), trigger, Clock::now()),
            trigger == Trigger::Startup && !s.show_claude_code,
        )
    };
    arm_poll_timer(hwnd);
    let Some(batch) = batch else { return };
    let target = SendHwnd::from_hwnd(hwnd);
    if let Err(error) = std::thread::Builder::new()
        .name("usage-poll".into())
        .spawn(move || {
            let layout_changed =
                trigger == Trigger::Startup && !check_after_poll && check_claude_availability();
            if layout_changed {
                // The old batch is invalidated by the config change. The next
                // timer will fetch each newly enabled service with fresh settings.
                save_state_settings();
            }
            let completed = batch.execute(|generation, config| {
                lock_state()
                    .as_ref()
                    .is_some_and(|s| s.polling.current(generation) && config == s.poll_config())
            });
            let changed = accept_poll(target.to_hwnd(), completed);
            if let Some(s) = lock_state().as_mut() {
                s.polling.finish();
            }
            unsafe {
                let _ = PostMessageW(
                    target.to_hwnd(),
                    WM_APP_USAGE_UPDATED,
                    WPARAM((changed || layout_changed) as usize),
                    LPARAM(layout_changed as isize),
                );
            }
            if check_after_poll {
                check_claude_availability();
            }
        })
    {
        diagnose::log_error("unable to start usage poll", error);
        if let Some(s) = lock_state().as_mut() {
            s.polling.finish();
        }
        unsafe {
            SetTimer(hwnd, TIMER_POLL, 30_000, None);
        }
    }
}

fn accept_poll(hwnd: HWND, completed: polling::Completed) -> bool {
    let (bytes, alerts, auth_notifications, notifications_changed) = {
        let mut state = lock_state();
        let Some(s) = state.as_mut() else {
            return false;
        };
        let config = s.poll_config();
        let mut data = s.data.unwrap_or_default();
        let changes = s.polling.accept(completed, config, &mut data, Clock::now());
        if let (Some(c), Some(raw)) = (&mut s.statistics.collector, changes.observation) {
            let previous = s.data.and_then(|d| d.codex);
            if changes.codex_cycles.account
                || changes.codex_cycles.weekly
                || raw.live.is_none_or(|v| {
                    v.account.is_none()
                        || v.plan.is_none()
                        || v.windows[1].is_none_or(|w| !w.valid_weekly(raw.at))
                        || previous.is_none_or(|p| {
                            p.codex_plan != v.plan
                                || p.codex_account.map(|a| a.statistics_input()) != v.account
                        })
                })
            {
                s.statistics.progress.snapshot = usage_statistics::Snapshot::default();
            }
            c.submit(raw);
        }
        if !changes.changed {
            return false;
        }
        if let Some(snapshot) = changes.snapshot {
            s.pace_snapshot = snapshot;
        }
        s.session_percent = data.claude_code.and_then(|u| u.session.percentage);
        s.weekly_percent = data.claude_code.and_then(|u| u.weekly.percentage);
        s.antigravity_session_percent = data.antigravity.and_then(|u| u.session.percentage);
        s.antigravity_weekly_percent = data.antigravity.and_then(|u| u.weekly.percentage);
        s.data = Some(data);
        refresh_usage_texts(s);
        let previous_notifications = s.notified_quota_windows.clone();
        let previous_owner = s.codex_alert_account;
        if let Some(codex) = changes.fresh.codex {
            update_codex_alert_scope(
                &mut s.notified_quota_windows,
                &mut s.codex_alert_account,
                codex.codex_account,
                &changes.codex_cycles,
            );
        }
        let alerts = collect_low_quota_alerts(s, &changes.fresh);
        let notifications_changed = previous_notifications != s.notified_quota_windows
            || (previous_owner != s.codex_alert_account
                && s.notified_quota_windows
                    .iter()
                    .any(|key| key.starts_with("codex:")));
        let strings = s.language.strings();
        let auth_notifications = changes
            .notify
            .into_iter()
            .map(|provider| match provider {
                Provider::Claude => (
                    tray_icon::TrayIconKind::Claude,
                    strings.token_expired_title,
                    strings.token_expired_body,
                ),
                Provider::Codex => (
                    tray_icon::TrayIconKind::Codex,
                    strings.codex_token_expired_title,
                    strings.codex_token_expired_body,
                ),
                Provider::Antigravity => (
                    tray_icon::TrayIconKind::Antigravity,
                    strings.antigravity_token_expired_title,
                    strings.antigravity_token_expired_body,
                ),
            })
            .collect::<Vec<_>>();
        (
            changes.history_bytes,
            alerts,
            auth_notifications,
            notifications_changed,
        )
    };
    if let Some(bytes) = bytes {
        pace::History::save(&bytes);
    }
    if notifications_changed {
        save_state_settings();
    }
    for alert in alerts {
        tray_icon::notify_balloon(hwnd, alert.kind, &alert.title, &alert.message);
    }
    for (kind, title, body) in auth_notifications {
        tray_icon::notify_balloon(hwnd, kind, title, body);
    }
    true
}

fn schedule_countdown_timer() {
    let state = lock_state();
    let Some(s) = state.as_ref() else { return };
    let hwnd = s.hwnd.to_hwnd();
    let data = s.data.unwrap_or_default();
    let delays = [data.claude_code, data.codex, data.antigravity]
        .into_iter()
        .flatten()
        .flat_map(|usage| [usage.session, usage.weekly])
        .filter_map(|section| poller::time_until_display_change(section.resets_at));
    let stale = s
        .pace_snapshot
        .until_stale(SystemTime::now(), s.poll_interval_ms);
    let expiry = s.statistics.progress.snapshot.expires - usage_statistics::now();
    let statistics_delay = (s.show_codex && s.statistics.options.enabled && expiry > 0)
        .then(|| Duration::from_millis(expiry as u64));
    let next = delays.chain(stale).chain(statistics_delay).min();
    drop(state);
    unsafe {
        let _ = KillTimer(hwnd, TIMER_COUNTDOWN);
        if let Some(delay) = next {
            SetTimer(
                hwnd,
                TIMER_COUNTDOWN,
                delay.as_millis().max(1000) as u32,
                None,
            );
        }
    }
}

fn check_theme_change() {
    let new_dark = theme::is_dark_mode();
    let changed = {
        let mut state = lock_state();
        if let Some(s) = state.as_mut() {
            if s.is_dark != new_dark {
                s.is_dark = new_dark;
                true
            } else {
                false
            }
        } else {
            false
        }
    };
    if changed {
        render_layered();
    }
}

fn check_language_change() {
    if update_language_change() {
        position_at_taskbar();
        render_layered();
    }
}

fn update_display() {
    let mut state = lock_state();
    let s = match state.as_mut() {
        Some(s) => s,
        None => return,
    };

    // On a countdown tick or wake, update the shell only when an actual
    // balance appears/disappears. Do not rebuild tray icons every second.
    let missing = |s: &AppState| (s.codex_session_text == "--", s.codex_weekly_text == "--");
    let before = missing(s);
    let snap = &mut s.statistics.progress.snapshot;
    let expired =
        snap.end != 0 && snap.at(usage_statistics::now()).hold == usage_statistics::Hold::Stale;
    if expired {
        *snap = snap.at(usage_statistics::now());
    }
    refresh_usage_texts(s);
    if s.show_codex && (missing(s) != before || expired) {
        let hwnd = s.hwnd.to_hwnd();
        drop(state);
        if let Some(icon) = tray_icon_data_from_state() {
            tray_icon::update(hwnd, &icon.tooltip);
        }
    }
}

fn suppress_tray_reposition_for(duration: Duration) {
    let mut until = SUPPRESS_TRAY_REPOSITION_UNTIL
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *until = Some(Instant::now() + duration);
}

fn tray_reposition_is_suppressed() -> bool {
    let now = Instant::now();
    let mut until = SUPPRESS_TRAY_REPOSITION_UNTIL
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    match *until {
        Some(deadline) if now < deadline => true,
        Some(_) => {
            *until = None;
            false
        }
        None => false,
    }
}

fn restore_taskbar_order() {
    let target = {
        let state = lock_state();
        state
            .as_ref()
            .filter(|s| s.embedded && s.widget_visible)
            .and_then(|s| s.taskbar_hwnd.map(|parent| (s.hwnd.to_hwnd(), parent)))
    };
    if let Some((hwnd, parent)) = target {
        unsafe {
            if GetParent(hwnd).ok() == Some(parent)
                && GetWindow(hwnd, GW_HWNDPREV).is_ok_and(|previous| !previous.is_invalid())
            {
                // HWND_TOP only reorders siblings; never raise the taskbar itself.
                if SetWindowPos(
                    hwnd,
                    HWND_TOP,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                )
                .is_err()
                {
                    diagnose::log("unable to restore taskbar child order");
                }
            }
        }
    }
}

fn position_at_taskbar() {
    refresh_dpi();
    // Drop the app-state lock before any Win32 call that may synchronously
    // re-enter our window procedure.
    let (hwnd, embedded, tray_offset, taskbar_hwnd) = {
        let state = lock_state();
        let s = match state.as_ref() {
            Some(s) => s,
            None => return,
        };

        // Don't fight the user's drag
        if s.dragging {
            return;
        }

        let taskbar_hwnd = match s.taskbar_hwnd {
            Some(h) => h,
            None => {
                diagnose::log("position_at_taskbar skipped: no taskbar handle");
                return;
            }
        };

        (s.hwnd.to_hwnd(), s.embedded, s.tray_offset, taskbar_hwnd)
    };

    let taskbar_rect = match native_interop::get_taskbar_rect(taskbar_hwnd) {
        Some(r) => r,
        None => {
            diagnose::log("position_at_taskbar skipped: unable to query taskbar rect");
            return;
        }
    };

    let taskbar_height = taskbar_rect.bottom - taskbar_rect.top;
    let mut tray_left = taskbar_rect.right;
    let anchor_top = taskbar_rect.top;
    let anchor_height = taskbar_height;

    if let Some(tray_hwnd) = native_interop::find_child_window(taskbar_hwnd, "TrayNotifyWnd") {
        if let Some(tray_rect) = native_interop::get_window_rect_safe(tray_hwnd) {
            tray_left = tray_rect.left;
        }
    }

    let widget_width = total_widget_width();
    let max_offset = (tray_left - taskbar_rect.left - widget_width).max(0);
    let tray_offset = tray_offset.clamp(0, max_offset);
    let offset_changed = {
        let mut state = lock_state();
        if let Some(s) = state.as_mut() {
            if s.tray_offset != tray_offset {
                s.tray_offset = tray_offset;
                true
            } else {
                false
            }
        } else {
            false
        }
    };
    if offset_changed {
        save_state_settings();
    }

    let widget_height = sc(WIDGET_HEIGHT);
    let y = compute_anchor_y(anchor_top, anchor_height, widget_height);
    if embedded {
        // Child window: coordinates relative to parent (taskbar)
        let x = tray_left - taskbar_rect.left - widget_width - tray_offset;
        native_interop::move_window(hwnd, x, y - taskbar_rect.top, widget_width, widget_height);
        restore_taskbar_order();
        diagnose::log(format!(
            "positioned embedded widget at x={x} y={} w={widget_width} h={widget_height}",
            y - taskbar_rect.top
        ));
    } else {
        // Topmost popup: screen coordinates
        let x = tray_left - widget_width - tray_offset;
        native_interop::move_window(hwnd, x, y, widget_width, widget_height);
        diagnose::log(format!(
            "positioned fallback widget at x={x} y={y} w={widget_width} h={widget_height}"
        ));
    }
}

fn compute_anchor_y(anchor_top: i32, anchor_height: i32, widget_height: i32) -> i32 {
    let anchor_bottom = anchor_top + anchor_height;
    (anchor_bottom - widget_height).max(anchor_top)
}

/// WinEvent callback for tray icon location changes
unsafe extern "system" fn on_tray_location_changed(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    static LAST_REPOSITION: Mutex<Option<std::time::Instant>> = Mutex::new(None);

    let is_tray = {
        let state = lock_state();
        state
            .as_ref()
            .and_then(|s| s.tray_notify_hwnd)
            .map(|h| h == hwnd)
            .unwrap_or(false)
    };

    if is_tray {
        if tray_reposition_is_suppressed() {
            return;
        }

        let should_reposition = {
            let mut last = LAST_REPOSITION.lock().unwrap_or_else(|e| e.into_inner());
            let now = std::time::Instant::now();
            if last
                .map(|t| now.duration_since(t).as_millis() > 500)
                .unwrap_or(true)
            {
                *last = Some(now);
                true
            } else {
                false
            }
        };
        if should_reposition {
            position_at_taskbar();
            render_layered();
        }
    }
}

/// Main window procedure
unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        statistics::MESSAGE => {
            statistics::changed(hwnd);
            LRESULT(0)
        }
        WM_APP_RESTORE_TASKBAR_ORDER => {
            restore_taskbar_order();
            LRESULT(0)
        }
        WM_PAINT => {
            // For non-embedded fallback, paint normally
            let embedded = {
                let state = lock_state();
                state.as_ref().map(|s| s.embedded).unwrap_or(false)
            };
            if embedded {
                // Layered windows don't use WM_PAINT; just validate the region
                let mut ps = PAINTSTRUCT::default();
                let _ = BeginPaint(hwnd, &mut ps);
                let _ = EndPaint(hwnd, &ps);
            } else {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                paint(hdc, hwnd);
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_DISPLAYCHANGE | WM_DPICHANGED_MSG | WM_SETTINGCHANGE => {
            hover::dismiss(hwnd);
            if diagnose::is_enabled() {
                let label = match msg {
                    WM_DISPLAYCHANGE => "WM_DISPLAYCHANGE",
                    WM_DPICHANGED_MSG => "WM_DPICHANGED",
                    _ => "WM_SETTINGCHANGE",
                };
                diagnose::log(format!(
                    "display/settings message {label} wparam={:?}",
                    wparam.0
                ));
            }
            if msg == WM_DPICHANGED_MSG {
                let new_dpi = (wparam.0 & 0xFFFF) as u32;
                CURRENT_DPI.store(new_dpi, Ordering::Relaxed);
            }
            if msg == WM_SETTINGCHANGE {
                check_theme_change();
                check_language_change();
            }
            refresh_dpi();
            position_at_taskbar();
            render_layered();
            LRESULT(0)
        }
        WM_POWERBROADCAST => {
            diagnose::log(format!(
                "power message WM_POWERBROADCAST wparam={:?}",
                wparam.0
            ));
            update_display();
            arm_poll_timer(hwnd);
            schedule_countdown_timer();
            position_at_taskbar();
            render_layered();
            LRESULT(1)
        }
        WM_TIMER => {
            let timer_id = wparam.0;
            match timer_id {
                TIMER_POLL => request_poll(hwnd, Trigger::Timer),
                TIMER_COUNTDOWN => {
                    update_display();
                    hover::refresh(hwnd);
                    render_layered();
                    schedule_countdown_timer();
                }
                TIMER_UPDATE_CHECK => {
                    begin_update_check(hwnd, false);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_APP_USAGE_UPDATED => {
            arm_poll_timer(hwnd);
            if wparam.0 == 0 {
                return LRESULT(0);
            }
            if lparam.0 != 0 {
                position_at_taskbar();
            }
            check_theme_change();
            check_language_change();
            render_layered();
            hover::refresh(hwnd);
            schedule_countdown_timer();
            suppress_tray_reposition_for(Duration::from_millis(
                TRAY_ICON_UPDATE_REPOSITION_SUPPRESS_MS,
            ));
            sync_tray_icons(hwnd);
            LRESULT(0)
        }
        WM_APP_UPDATE_CHECK_COMPLETE => {
            schedule_auto_update_check(hwnd);
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let is_dragging = {
                let state = lock_state();
                state.as_ref().map(|s| s.dragging).unwrap_or(false)
            };
            if is_dragging {
                let cursor = LoadCursorW(HINSTANCE::default(), IDC_SIZEWE).unwrap_or_default();
                SetCursor(cursor);
                return LRESULT(1);
            }
            if cursor_is_on_drag_handle(hwnd) {
                let cursor = LoadCursorW(HINSTANCE::default(), IDC_SIZEWE).unwrap_or_default();
                SetCursor(cursor);
                return LRESULT(1);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        hover::HOVER => {
            hover::show(hwnd);
            LRESULT(0)
        }
        hover::LEAVE => {
            hover::dismiss(hwnd);
            LRESULT(0)
        }
        WM_SHOWWINDOW if wparam.0 == 0 => {
            hover::dismiss(hwnd);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_RBUTTONDOWN | WM_CANCELMODE | WM_ENTERMENULOOP | WM_MOVE | WM_SIZE => {
            hover::dismiss(hwnd);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_LBUTTONDOWN => {
            hover::dismiss(hwnd);
            let client_x = (lparam.0 & 0xFFFF) as i16 as i32;
            let client_y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            if !is_drag_handle_point(client_x, client_y) {
                return LRESULT(0);
            }

            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let mut state = lock_state();
            if let Some(s) = state.as_mut() {
                s.dragging = true;
                s.drag_start_mouse_x = pt.x;
                s.drag_start_client_x = client_x;
                s.drag_start_offset = s.tray_offset;
            }
            SetCapture(hwnd);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let is_dragging = {
                let state = lock_state();
                state.as_ref().map(|s| s.dragging).unwrap_or(false)
            };
            if !is_dragging {
                hover::track(hwnd);
            }
            if is_dragging {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                let move_target = {
                    let mut state = lock_state();
                    let s = match state.as_mut() {
                        Some(s) => s,
                        None => return LRESULT(0),
                    };

                    // Moving mouse left = positive delta = larger offset (further left)
                    let delta = s.drag_start_mouse_x - pt.x;
                    let mut new_offset = s.drag_start_offset + delta;

                    // Clamp: offset >= 0 (can't go right of default)
                    if new_offset < 0 {
                        new_offset = 0;
                    }

                    let taskbar_hwnd = s.taskbar_hwnd;
                    let embedded = s.embedded;
                    let hwnd_val = s.hwnd.to_hwnd();

                    // Clamp: don't go past left edge of taskbar
                    if let Some(taskbar_hwnd) = taskbar_hwnd {
                        if let Some(taskbar_rect) = native_interop::get_taskbar_rect(taskbar_hwnd) {
                            let mut tray_left = taskbar_rect.right;
                            if let Some(tray_hwnd) =
                                native_interop::find_child_window(taskbar_hwnd, "TrayNotifyWnd")
                            {
                                if let Some(tray_rect) =
                                    native_interop::get_window_rect_safe(tray_hwnd)
                                {
                                    tray_left = tray_rect.left;
                                }
                            }
                            let widget_width = total_widget_width_for_state(s);
                            let max_offset = (tray_left - taskbar_rect.left - widget_width).max(0);
                            if new_offset > max_offset {
                                new_offset = max_offset;
                            }

                            s.tray_offset = new_offset;

                            let taskbar_height = taskbar_rect.bottom - taskbar_rect.top;
                            let anchor_top = taskbar_rect.top;
                            let anchor_height = taskbar_height;
                            let widget_height = sc(WIDGET_HEIGHT);
                            let y = compute_anchor_y(anchor_top, anchor_height, widget_height);
                            let x = if embedded {
                                tray_left - taskbar_rect.left - widget_width - new_offset
                            } else {
                                tray_left - widget_width - new_offset
                            };
                            Some((
                                hwnd_val,
                                embedded,
                                x,
                                y,
                                taskbar_rect.top,
                                widget_width,
                                widget_height,
                            ))
                        } else {
                            s.tray_offset = new_offset;
                            None
                        }
                    } else {
                        s.tray_offset = new_offset;
                        None
                    }
                };

                if let Some((hwnd_val, embedded, x, y, taskbar_top, widget_width, widget_height)) =
                    move_target
                {
                    if embedded {
                        native_interop::move_window(
                            hwnd_val,
                            x,
                            y - taskbar_top,
                            widget_width,
                            widget_height,
                        );
                    } else {
                        native_interop::move_window(hwnd_val, x, y, widget_width, widget_height);
                    }
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let drag_result = {
                let mut state = lock_state();
                if let Some(s) = state.as_mut() {
                    if s.dragging {
                        s.dragging = false;
                        Some((s.taskbar_index, s.drag_start_client_x))
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some((current_taskbar_index, drag_start_client_x)) = drag_result {
                let _ = ReleaseCapture();
                if let Some((target_index, target_taskbar)) = taskbar_at_point(pt) {
                    if target_index != current_taskbar_index {
                        let new_offset = offset_for_drop_point(
                            target_taskbar.hwnd,
                            target_taskbar.rect,
                            pt,
                            drag_start_client_x,
                        );
                        {
                            let mut state = lock_state();
                            if let Some(s) = state.as_mut() {
                                s.tray_offset = new_offset;
                            }
                        }
                        if attach_to_taskbar(hwnd, None, target_index) {
                            position_at_taskbar();
                            render_layered();
                        }
                    }
                }
                save_state_settings();
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            show_context_menu(hwnd);
            LRESULT(0)
        }
        WM_COMMAND => {
            hover::dismiss(hwnd);
            let id = wparam.0 as u16;
            match id {
                statistics::FIRST..=statistics::LAST => statistics::command(hwnd, id),
                1 => request_poll(hwnd, Trigger::Manual),
                IDM_PACE_DETAILS => {
                    let (title, message) = pace_details();
                    show_info_message(hwnd, &title, &message);
                }
                IDM_VERSION_ACTION => {
                    let (install_channel, release) = {
                        let state = lock_state();
                        match state.as_ref() {
                            Some(s) => (
                                s.install_channel,
                                match &s.update_status {
                                    UpdateStatus::Available(release) => Some(release.clone()),
                                    _ => None,
                                },
                            ),
                            None => (InstallChannel::Portable, None),
                        }
                    };

                    match install_channel {
                        InstallChannel::Winget => {
                            if release.is_some() {
                                begin_winget_update(hwnd);
                            } else {
                                begin_update_check(hwnd, true);
                            }
                        }
                        InstallChannel::Portable => {
                            if let Some(release) = release {
                                begin_update_apply(hwnd, release);
                            } else {
                                begin_update_check(hwnd, true);
                            }
                        }
                    }
                }
                2 => {
                    let hook = {
                        let state = lock_state();
                        state.as_ref().and_then(|s| s.win_event_hook)
                    };
                    if let Some(h) = hook {
                        native_interop::unhook_win_event(h);
                    }
                    PostQuitMessage(0);
                }
                IDM_RESET_POSITION => {
                    {
                        let mut state = lock_state();
                        if let Some(s) = state.as_mut() {
                            s.tray_offset = 0;
                        }
                    }
                    save_state_settings();
                    position_at_taskbar();
                }
                id if (IDM_MONITOR_BASE..IDM_MONITOR_BASE + 16).contains(&id) => {
                    let menu_index = (id - IDM_MONITOR_BASE) as usize;
                    let target_monitor_id = MONITOR_MENU_IDS
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .get(menu_index)
                        .cloned();
                    let target_monitor_id =
                        native_interop::find_taskbars().into_iter().find(|taskbar| {
                            target_monitor_id
                                .as_deref()
                                .is_some_and(|id| taskbar.monitor_id == id)
                        });
                    if let Some(target_monitor) = target_monitor_id {
                        let target_monitor_id = target_monitor.monitor_id.clone();
                        {
                            let mut state = lock_state();
                            if let Some(s) = state.as_mut() {
                                s.taskbar_monitor_id = Some(target_monitor_id.clone());
                                s.taskbar_exact_only = false;
                            }
                        }
                        if attach_to_taskbar(hwnd, Some(&target_monitor_id), 0) {
                            save_state_settings();
                            position_at_taskbar();
                            render_layered();
                        }
                    }
                }
                IDM_ALLOW_MODEL_CALLS => {
                    if let Some(s) = lock_state().as_mut() {
                        s.allow_model_calls = !s.allow_model_calls;
                    }
                    request_poll(hwnd, Trigger::Settings);
                    save_state_settings();
                }
                IDM_START_WITH_WINDOWS => {
                    set_startup_enabled(!is_startup_enabled());
                }
                IDM_FREQ_1MIN | IDM_FREQ_5MIN | IDM_FREQ_15MIN | IDM_FREQ_1HOUR => {
                    let new_interval = match id {
                        IDM_FREQ_1MIN => POLL_1_MIN,
                        IDM_FREQ_5MIN => POLL_5_MIN,
                        IDM_FREQ_15MIN => POLL_15_MIN,
                        IDM_FREQ_1HOUR => POLL_1_HOUR,
                        _ => POLL_15_MIN,
                    };
                    {
                        let mut state = lock_state();
                        if let Some(s) = state.as_mut() {
                            s.poll_interval_ms = new_interval;
                        }
                    }
                    request_poll(hwnd, Trigger::Settings);
                    save_state_settings();
                    schedule_countdown_timer();
                }
                IDM_SHOW_SESSION_WINDOW | IDM_SHOW_WEEKLY_WINDOW | IDM_SHOW_EFFICIENCY => {
                    statistics::toggle(hwnd, id)
                }
                IDM_ALERT_OFF | IDM_ALERT_10 | IDM_ALERT_20 | IDM_ALERT_30 => {
                    let threshold = match id {
                        IDM_ALERT_10 => 10,
                        IDM_ALERT_20 => 20,
                        IDM_ALERT_30 => 30,
                        _ => 0,
                    };
                    let alerts = {
                        let mut state = lock_state();
                        if let Some(s) = state.as_mut() {
                            s.alert_threshold_percent = threshold;
                            if let Some(data) = s.data {
                                collect_low_quota_alerts(s, &data)
                            } else {
                                Vec::new()
                            }
                        } else {
                            Vec::new()
                        }
                    };
                    for alert in &alerts {
                        tray_icon::notify_balloon(hwnd, alert.kind, &alert.title, &alert.message);
                    }
                    save_state_settings();
                }
                IDM_MODEL_CLAUDE_CODE | IDM_MODEL_CODEX | IDM_MODEL_ANTIGRAVITY => {
                    {
                        let mut state = lock_state();
                        if let Some(s) = state.as_mut() {
                            match id {
                                IDM_MODEL_CLAUDE_CODE => {
                                    if s.claude_code_available
                                        && (s.show_codex
                                            || s.show_antigravity
                                            || !s.show_claude_code)
                                    {
                                        s.show_claude_code = !s.show_claude_code;
                                    }
                                }
                                IDM_MODEL_CODEX => {
                                    if s.show_claude_code || s.show_antigravity || !s.show_codex {
                                        s.show_codex = !s.show_codex;
                                    }
                                }
                                IDM_MODEL_ANTIGRAVITY => {
                                    if s.show_claude_code || s.show_codex || !s.show_antigravity {
                                        s.show_antigravity = !s.show_antigravity;
                                    }
                                }
                                _ => {}
                            }
                            statistics::normalize_windows(
                                &mut s.show_session_window,
                                &mut s.show_weekly_window,
                                s.show_codex && !s.show_claude_code && !s.show_antigravity,
                                s.statistics.options.show_efficiency,
                            );
                            if !s.show_codex {
                                s.statistics.progress.snapshot =
                                    usage_statistics::Snapshot::default();
                            }
                            if let Some(data) = s.data.as_mut() {
                                if !s.show_claude_code {
                                    data.claude_code = None;
                                }
                                if !s.show_codex {
                                    data.codex = None;
                                }
                                if !s.show_antigravity {
                                    data.antigravity = None;
                                }
                            }
                            refresh_usage_texts(s);
                        }
                    }
                    request_poll(hwnd, Trigger::Settings);
                    save_state_settings();
                    position_at_taskbar();
                    render_layered();
                    sync_tray_icons(hwnd);
                }
                IDM_LANG_SYSTEM
                | IDM_LANG_ENGLISH
                | IDM_LANG_DUTCH
                | IDM_LANG_SPANISH
                | IDM_LANG_FRENCH
                | IDM_LANG_GERMAN
                | IDM_LANG_JAPANESE
                | IDM_LANG_KOREAN
                | IDM_LANG_SIMPLIFIED_CHINESE
                | IDM_LANG_TRADITIONAL_CHINESE
                | IDM_LANG_RUSSIAN
                | IDM_LANG_PORTUGUESE_BRAZIL => {
                    let language_override = match id {
                        IDM_LANG_SYSTEM => None,
                        IDM_LANG_ENGLISH => Some(LanguageId::English),
                        IDM_LANG_DUTCH => Some(LanguageId::Dutch),
                        IDM_LANG_SPANISH => Some(LanguageId::Spanish),
                        IDM_LANG_FRENCH => Some(LanguageId::French),
                        IDM_LANG_GERMAN => Some(LanguageId::German),
                        IDM_LANG_JAPANESE => Some(LanguageId::Japanese),
                        IDM_LANG_KOREAN => Some(LanguageId::Korean),
                        IDM_LANG_SIMPLIFIED_CHINESE => Some(LanguageId::SimplifiedChinese),
                        IDM_LANG_TRADITIONAL_CHINESE => Some(LanguageId::TraditionalChinese),
                        IDM_LANG_RUSSIAN => Some(LanguageId::Russian),
                        IDM_LANG_PORTUGUESE_BRAZIL => Some(LanguageId::PortugueseBrazil),
                        _ => None,
                    };
                    {
                        let mut state = lock_state();
                        if let Some(s) = state.as_mut() {
                            apply_language_to_state(s, language_override);
                        }
                    }
                    save_state_settings();
                    position_at_taskbar();
                    render_layered();
                }
                id if id == tray_icon::IDM_TOGGLE_WIDGET => {
                    toggle_widget_visibility(hwnd);
                }
                _ => {}
            }
            LRESULT(0)
        }
        _ if msg == WM_APP_TRAY => {
            match tray_icon::handle_message(lparam) {
                tray_icon::TrayAction::ToggleWidget => {
                    toggle_widget_visibility(hwnd);
                }
                tray_icon::TrayAction::ShowContextMenu => {
                    show_context_menu(hwnd);
                }
                tray_icon::TrayAction::None => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            EXIT_REQUESTED.store(true, Ordering::Relaxed);
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            hover::dismiss(hwnd);
            let hook = {
                let state = lock_state();
                state.as_ref().and_then(|s| s.win_event_hook)
            };
            if let Some(h) = hook {
                native_interop::unhook_win_event(h);
            }
            tray_icon::remove_all(hwnd);
            let embedded = {
                let state = lock_state();
                state.as_ref().map(|s| s.embedded).unwrap_or(false)
            };
            if EXIT_REQUESTED.load(Ordering::Relaxed) || !embedded {
                PostQuitMessage(0);
            } else {
                diagnose::log("embedded window destroyed externally; watchdog remains active");
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn show_context_menu(hwnd: HWND) {
    hover::dismiss(hwnd);
    unsafe {
        let (
            current_interval,
            allow_model_calls,
            strings,
            language,
            language_override,
            install_channel,
            update_status,
            widget_visible,
            show_claude_code,
            claude_code_available,
            show_codex,
            show_antigravity,
            show_session_window,
            show_weekly_window,
            alert_threshold_percent,
            taskbar_monitor_id,
        ) = {
            let state = lock_state();
            match state.as_ref() {
                Some(s) => (
                    s.poll_interval_ms,
                    s.allow_model_calls,
                    s.language.strings(),
                    s.language,
                    s.language_override,
                    s.install_channel,
                    s.update_status.clone(),
                    s.widget_visible,
                    s.show_claude_code,
                    s.claude_code_available,
                    s.show_codex,
                    s.show_antigravity,
                    s.show_session_window,
                    s.show_weekly_window,
                    s.alert_threshold_percent,
                    s.taskbar_monitor_id.clone(),
                ),
                None => (
                    POLL_15_MIN,
                    false,
                    LanguageId::English.strings(),
                    LanguageId::English,
                    None,
                    InstallChannel::Portable,
                    UpdateStatus::Idle,
                    true,
                    true,
                    false,
                    false,
                    false,
                    true,
                    true,
                    0,
                    None,
                ),
            }
        };

        let menu = CreatePopupMenu().unwrap();

        let pace_label = native_interop::wide_str(strings.pace.menu);
        let _ = AppendMenuW(
            menu,
            MENU_ITEM_FLAGS(0),
            IDM_PACE_DETAILS as usize,
            PCWSTR::from_raw(pace_label.as_ptr()),
        );

        let refresh_str = native_interop::wide_str(strings.refresh);
        let _ = AppendMenuW(
            menu,
            MENU_ITEM_FLAGS(0),
            1,
            PCWSTR::from_raw(refresh_str.as_ptr()),
        );

        // Update Frequency submenu
        let freq_menu = CreatePopupMenu().unwrap();
        let freq_items: [(u16, u32, &str); 4] = [
            (IDM_FREQ_1MIN, POLL_1_MIN, strings.one_minute),
            (IDM_FREQ_5MIN, POLL_5_MIN, strings.five_minutes),
            (IDM_FREQ_15MIN, POLL_15_MIN, strings.fifteen_minutes),
            (IDM_FREQ_1HOUR, POLL_1_HOUR, strings.one_hour),
        ];
        for (id, interval, label) in freq_items {
            let label_str = native_interop::wide_str(label);
            let flags = if interval == current_interval {
                MF_CHECKED
            } else {
                MENU_ITEM_FLAGS(0)
            };
            let _ = AppendMenuW(
                freq_menu,
                flags,
                id as usize,
                PCWSTR::from_raw(label_str.as_ptr()),
            );
        }

        let freq_label = native_interop::wide_str(strings.update_frequency);
        let _ = AppendMenuW(
            menu,
            MF_POPUP,
            freq_menu.0 as usize,
            PCWSTR::from_raw(freq_label.as_ptr()),
        );

        // Models submenu
        let models_menu = CreatePopupMenu().unwrap();
        let claude_label = claude_code_menu_label(strings, language, claude_code_available);
        let claude_model = native_interop::wide_str(&claude_label);
        let claude_flags = if !claude_code_available {
            MF_GRAYED
        } else if show_claude_code {
            MF_CHECKED
        } else {
            MENU_ITEM_FLAGS(0)
        };
        let _ = AppendMenuW(
            models_menu,
            claude_flags,
            IDM_MODEL_CLAUDE_CODE as usize,
            PCWSTR::from_raw(claude_model.as_ptr()),
        );

        let codex_model = native_interop::wide_str(strings.codex_model);
        let codex_flags = if show_codex {
            MF_CHECKED
        } else {
            MENU_ITEM_FLAGS(0)
        };
        let _ = AppendMenuW(
            models_menu,
            codex_flags,
            IDM_MODEL_CODEX as usize,
            PCWSTR::from_raw(codex_model.as_ptr()),
        );

        let antigravity_model = native_interop::wide_str(strings.antigravity_model);
        let antigravity_flags = if show_antigravity {
            MF_CHECKED
        } else {
            MENU_ITEM_FLAGS(0)
        };
        let _ = AppendMenuW(
            models_menu,
            antigravity_flags,
            IDM_MODEL_ANTIGRAVITY as usize,
            PCWSTR::from_raw(antigravity_model.as_ptr()),
        );

        let models_label = native_interop::wide_str(strings.models);
        let _ = AppendMenuW(
            menu,
            MF_POPUP,
            models_menu.0 as usize,
            PCWSTR::from_raw(models_label.as_ptr()),
        );

        // Display choices are independent from collection.
        let usage_menu = CreatePopupMenu().unwrap();
        let session_label = native_interop::wide_str(language.stats().session);
        let session_flags = if show_session_window {
            MF_CHECKED
        } else {
            MENU_ITEM_FLAGS(0)
        };
        let _ = AppendMenuW(
            usage_menu,
            session_flags,
            IDM_SHOW_SESSION_WINDOW as usize,
            PCWSTR::from_raw(session_label.as_ptr()),
        );
        let weekly_label = native_interop::wide_str(language.stats().weekly);
        let weekly_flags = if show_weekly_window {
            MF_CHECKED
        } else {
            MENU_ITEM_FLAGS(0)
        };
        let _ = AppendMenuW(
            usage_menu,
            weekly_flags,
            IDM_SHOW_WEEKLY_WINDOW as usize,
            PCWSTR::from_raw(weekly_label.as_ptr()),
        );
        if !gdiplus_text_enabled() {
            let (checked, busy) = lock_state()
                .as_ref()
                .map(|s| (s.statistics.options.show_efficiency, s.statistics.busy()))
                .unwrap_or_default();
            let mut flags = if checked {
                MF_CHECKED
            } else {
                MENU_ITEM_FLAGS(0)
            };
            if !show_codex || busy {
                flags |= MF_GRAYED;
            }
            let name = native_interop::wide_str(language.stats().adjusted);
            let _ = AppendMenuW(
                usage_menu,
                flags,
                IDM_SHOW_EFFICIENCY as usize,
                PCWSTR(name.as_ptr()),
            );
        }
        let usage_label = native_interop::wide_str(language.stats().display);
        let _ = AppendMenuW(
            menu,
            MF_POPUP,
            usage_menu.0 as usize,
            PCWSTR::from_raw(usage_label.as_ptr()),
        );

        statistics::append(menu, language);

        // Low-quota alert threshold submenu. Zero means opt-out.
        let alert_menu = CreatePopupMenu().unwrap();
        let alert_items = [
            (
                IDM_ALERT_OFF,
                0u8,
                if language == LanguageId::SimplifiedChinese {
                    "关闭"
                } else {
                    "Off"
                },
            ),
            (
                IDM_ALERT_10,
                10u8,
                if language == LanguageId::SimplifiedChinese {
                    "剩余 10%"
                } else {
                    "10% remaining"
                },
            ),
            (
                IDM_ALERT_20,
                20u8,
                if language == LanguageId::SimplifiedChinese {
                    "剩余 20%"
                } else {
                    "20% remaining"
                },
            ),
            (
                IDM_ALERT_30,
                30u8,
                if language == LanguageId::SimplifiedChinese {
                    "剩余 30%"
                } else {
                    "30% remaining"
                },
            ),
        ];
        for (id, threshold, label) in alert_items {
            let label = native_interop::wide_str(label);
            let flags = if alert_threshold_percent == threshold {
                MF_CHECKED
            } else {
                MENU_ITEM_FLAGS(0)
            };
            let _ = AppendMenuW(
                alert_menu,
                flags,
                id as usize,
                PCWSTR::from_raw(label.as_ptr()),
            );
        }
        let alert_label = native_interop::wide_str(if language == LanguageId::SimplifiedChinese {
            "额度提醒"
        } else {
            "Quota alerts"
        });
        let _ = AppendMenuW(
            menu,
            MF_POPUP,
            alert_menu.0 as usize,
            PCWSTR::from_raw(alert_label.as_ptr()),
        );

        // Settings submenu
        let settings_menu = CreatePopupMenu().unwrap();

        let model_call_label = native_interop::wide_str(strings.pace.allow_model);
        let _ = AppendMenuW(
            settings_menu,
            if allow_model_calls {
                MF_CHECKED
            } else {
                MENU_ITEM_FLAGS(0)
            },
            IDM_ALLOW_MODEL_CALLS as usize,
            PCWSTR::from_raw(model_call_label.as_ptr()),
        );

        let startup_str = native_interop::wide_str(strings.start_with_windows);
        let startup_flags = if is_startup_enabled() {
            MF_CHECKED
        } else {
            MENU_ITEM_FLAGS(0)
        };
        let _ = AppendMenuW(
            settings_menu,
            startup_flags,
            IDM_START_WITH_WINDOWS as usize,
            PCWSTR::from_raw(startup_str.as_ptr()),
        );

        let reset_pos_str = native_interop::wide_str(strings.reset_position);
        let _ = AppendMenuW(
            settings_menu,
            MENU_ITEM_FLAGS(0),
            IDM_RESET_POSITION as usize,
            PCWSTR::from_raw(reset_pos_str.as_ptr()),
        );

        let monitor_menu = CreatePopupMenu().unwrap();
        let taskbars = native_interop::find_taskbars();
        {
            let mut menu_ids = MONITOR_MENU_IDS
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            *menu_ids = taskbars
                .iter()
                .map(|taskbar| taskbar.monitor_id.clone())
                .collect();
        }
        for (index, taskbar) in taskbars.iter().enumerate() {
            let label = native_interop::wide_str(&format!(
                "{} ({})",
                taskbar.display_name,
                taskbar.device_name.trim_start_matches("\\\\.\\")
            ));
            let _ = AppendMenuW(
                monitor_menu,
                MENU_ITEM_FLAGS(0),
                (IDM_MONITOR_BASE + index as u16) as usize,
                PCWSTR::from_raw(label.as_ptr()),
            );
        }
        let exact_only = lock_state().as_ref().is_some_and(|s| s.taskbar_exact_only);
        if let (Some(selected_index), _) =
            preferred_taskbar(&taskbars, taskbar_monitor_id.as_deref(), exact_only)
        {
            let _ = CheckMenuRadioItem(
                monitor_menu,
                IDM_MONITOR_BASE as u32,
                (IDM_MONITOR_BASE + taskbars.len() as u16 - 1) as u32,
                (IDM_MONITOR_BASE + selected_index as u16) as u32,
                MF_BYCOMMAND.0,
            );
        }
        if taskbars.is_empty() {
            let label = native_interop::wide_str(if language == LanguageId::Japanese {
                "モニターが見つかりません"
            } else {
                "No monitors found"
            });
            let _ = AppendMenuW(monitor_menu, MF_GRAYED, 0, PCWSTR::from_raw(label.as_ptr()));
        }
        let monitor_label = native_interop::wide_str(if language == LanguageId::Japanese {
            "表示モニター"
        } else {
            "Display monitor"
        });
        let _ = AppendMenuW(
            settings_menu,
            MF_POPUP,
            monitor_menu.0 as usize,
            PCWSTR::from_raw(monitor_label.as_ptr()),
        );

        let language_menu = CreatePopupMenu().unwrap();
        let system_label = native_interop::wide_str(strings.system_default);
        let system_flags = if language_override.is_none() {
            MF_CHECKED
        } else {
            MENU_ITEM_FLAGS(0)
        };
        let _ = AppendMenuW(
            language_menu,
            system_flags,
            IDM_LANG_SYSTEM as usize,
            PCWSTR::from_raw(system_label.as_ptr()),
        );

        for language in LanguageId::ALL {
            let id = match language {
                LanguageId::English => IDM_LANG_ENGLISH,
                LanguageId::Dutch => IDM_LANG_DUTCH,
                LanguageId::Spanish => IDM_LANG_SPANISH,
                LanguageId::French => IDM_LANG_FRENCH,
                LanguageId::German => IDM_LANG_GERMAN,
                LanguageId::Japanese => IDM_LANG_JAPANESE,
                LanguageId::Korean => IDM_LANG_KOREAN,
                LanguageId::SimplifiedChinese => IDM_LANG_SIMPLIFIED_CHINESE,
                LanguageId::TraditionalChinese => IDM_LANG_TRADITIONAL_CHINESE,
                LanguageId::Russian => IDM_LANG_RUSSIAN,
                LanguageId::PortugueseBrazil => IDM_LANG_PORTUGUESE_BRAZIL,
            };
            let label_str = native_interop::wide_str(language.native_name());
            let flags = if language_override == Some(language) {
                MF_CHECKED
            } else {
                MENU_ITEM_FLAGS(0)
            };
            let _ = AppendMenuW(
                language_menu,
                flags,
                id as usize,
                PCWSTR::from_raw(label_str.as_ptr()),
            );
        }

        let language_label = native_interop::wide_str(strings.language);
        let _ = AppendMenuW(
            settings_menu,
            MF_POPUP,
            language_menu.0 as usize,
            PCWSTR::from_raw(language_label.as_ptr()),
        );

        let _ = AppendMenuW(settings_menu, MF_SEPARATOR, 0, PCWSTR::null());

        let version_label =
            version_action_label(strings, language, install_channel, &update_status);
        let version_str = native_interop::wide_str(&version_label);
        let version_flags = if matches!(
            update_status,
            UpdateStatus::Checking | UpdateStatus::Applying
        ) {
            MF_GRAYED
        } else {
            MENU_ITEM_FLAGS(0)
        };
        let _ = AppendMenuW(
            settings_menu,
            version_flags,
            IDM_VERSION_ACTION as usize,
            PCWSTR::from_raw(version_str.as_ptr()),
        );

        let settings_label = native_interop::wide_str(strings.settings);
        let _ = AppendMenuW(
            menu,
            MF_POPUP,
            settings_menu.0 as usize,
            PCWSTR::from_raw(settings_label.as_ptr()),
        );

        let widget_label = native_interop::wide_str(strings.show_widget);
        let widget_flags = if widget_visible {
            MF_CHECKED
        } else {
            MENU_ITEM_FLAGS(0)
        };
        let _ = AppendMenuW(
            menu,
            widget_flags,
            tray_icon::IDM_TOGGLE_WIDGET as usize,
            PCWSTR::from_raw(widget_label.as_ptr()),
        );

        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

        let exit_str = native_interop::wide_str(strings.exit);
        let _ = AppendMenuW(
            menu,
            MENU_ITEM_FLAGS(0),
            2,
            PCWSTR::from_raw(exit_str.as_ptr()),
        );

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, None);
        let _ = DestroyMenu(menu);
    }
}

/// Paint for non-embedded fallback (normal WM_PAINT path)
fn paint(hdc: HDC, hwnd: HWND) {
    let (
        is_dark,
        language,
        strings,
        session_pct,
        session_text,
        weekly_pct,
        weekly_text,
        snapshot,
        codex_session_text,
        codex_weekly_text,
        antigravity_session_pct,
        antigravity_session_text,
        antigravity_weekly_pct,
        antigravity_weekly_text,
        show_claude_code,
        show_codex,
        show_antigravity,
        show_session_window,
        show_weekly_window,
        efficiency,
    ) = {
        let state = lock_state();
        match state.as_ref() {
            Some(s) => (
                s.is_dark,
                s.language,
                s.language.strings(),
                s.session_percent,
                s.session_text.clone(),
                s.weekly_percent,
                s.weekly_text.clone(),
                s.codex_snapshot(SystemTime::now()),
                s.codex_session_text.clone(),
                s.codex_weekly_text.clone(),
                s.antigravity_session_percent,
                s.antigravity_session_text.clone(),
                s.antigravity_weekly_percent,
                s.antigravity_weekly_text.clone(),
                s.show_claude_code,
                s.show_codex,
                s.show_antigravity,
                s.show_session_window,
                s.show_weekly_window,
                statistics::badge(s),
            ),
            None => return,
        }
    };

    let accent = claude_accent_color();
    let codex_accent = codex_accent_color(is_dark);
    let antigravity_accent = antigravity_accent_color();
    let track = if is_dark {
        Color::from_hex("#444444")
    } else {
        Color::from_hex("#AAAAAA")
    };
    let text_color = if is_dark {
        Color::from_hex("#F5F5F5")
    } else {
        Color::from_hex("#404040")
    };
    let bg_color = if is_dark {
        Color::from_hex("#1C1C1C")
    } else {
        Color::from_hex("#F3F3F3")
    };

    unsafe {
        let mut client_rect = RECT::default();
        let _ = GetClientRect(hwnd, &mut client_rect);
        let width = client_rect.right - client_rect.left;
        let height = client_rect.bottom - client_rect.top;

        if width <= 0 || height <= 0 {
            return;
        }

        let mem_dc = CreateCompatibleDC(hdc);
        let mem_bmp = CreateCompatibleBitmap(hdc, width, height);
        let old_bmp = SelectObject(mem_dc, mem_bmp);

        paint_content(
            mem_dc,
            width,
            height,
            is_dark,
            &bg_color,
            &text_color,
            &accent,
            &track,
            language,
            strings,
            session_pct,
            &session_text,
            weekly_pct,
            &weekly_text,
            snapshot,
            &codex_session_text,
            &codex_weekly_text,
            antigravity_session_pct,
            &antigravity_session_text,
            antigravity_weekly_pct,
            &antigravity_weekly_text,
            show_claude_code,
            show_codex,
            show_antigravity,
            show_session_window,
            show_weekly_window,
            efficiency.as_ref(),
            &codex_accent,
            &antigravity_accent,
        );

        let _ = BitBlt(hdc, 0, 0, width, height, mem_dc, 0, 0, SRCCOPY);

        SelectObject(mem_dc, old_bmp);
        let _ = DeleteObject(mem_bmp);
        let _ = DeleteDC(mem_dc);
    }
}

fn draw_row(
    hdc: HDC,
    x: i32,
    y: i32,
    is_dark: bool,
    text_color: &Color,
    label: &str,
    claude_percent: f64,
    claude_text: &str,
    codex_percent: f64,
    codex_text: &str,
    codex_level: pace::Level,
    antigravity_percent: f64,
    antigravity_text: &str,
    show_claude_code: bool,
    show_codex: bool,
    show_antigravity: bool,
    claude_accent: &Color,
    codex_accent: &Color,
    antigravity_accent: &Color,
    track: &Color,
    label_width: i32,
    text_width: i32,
) {
    let seg_h = sc(SEGMENT_H);
    let active_models = active_model_count(show_claude_code, show_codex, show_antigravity);
    let segment_count = row_bar_segment_count(active_models);
    let use_model_text_colors = active_models > 1;
    let claude_value_color = if use_model_text_colors {
        claude_usage_text_color(is_dark)
    } else {
        *text_color
    };
    let mut codex_value_color = if use_model_text_colors {
        codex_usage_text_color(is_dark)
    } else {
        *text_color
    };
    let antigravity_value_color = if use_model_text_colors {
        antigravity_usage_text_color(is_dark)
    } else {
        *text_color
    };
    let pace_color = codex_pace_color(codex_level, is_dark);
    if let Some(color) = pace_color {
        codex_value_color = color;
    }
    let codex_accent = pace_color.as_ref().unwrap_or(codex_accent);

    unsafe {
        let label_width_px = sc(label_width);
        if !draw_widget_text(hdc, label, x, y, label_width_px, seg_h, *text_color) {
            let _ = SetTextColor(hdc, COLORREF(text_color.to_colorref()));
            let mut label_wide: Vec<u16> = label.encode_utf16().collect();
            let mut label_rect = RECT {
                left: x,
                top: y,
                right: x + label_width_px,
                bottom: y + seg_h,
            };
            let _ = DrawTextW(
                hdc,
                &mut label_wide,
                &mut label_rect,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
        }

        let mut model_x = x + sc(label_width) + sc(LABEL_RIGHT_MARGIN);
        if show_claude_code {
            draw_usage_bar(
                hdc,
                model_x,
                y,
                segment_count,
                claude_percent,
                claude_text,
                claude_accent,
                track,
                &claude_value_color,
                text_width,
            );
            model_x += model_usage_width(segment_count, text_width) + sc(MODEL_RIGHT_MARGIN);
        }
        if show_codex {
            draw_usage_bar(
                hdc,
                model_x,
                y,
                segment_count,
                codex_percent,
                codex_text,
                codex_accent,
                track,
                &codex_value_color,
                text_width,
            );
            model_x += model_usage_width(segment_count, text_width) + sc(MODEL_RIGHT_MARGIN);
        }
        if show_antigravity {
            draw_usage_bar(
                hdc,
                model_x,
                y,
                segment_count,
                antigravity_percent,
                antigravity_text,
                antigravity_accent,
                track,
                &antigravity_value_color,
                text_width,
            );
        }
    }
}

fn model_usage_width(segment_count: i32, text_width: i32) -> i32 {
    (sc(SEGMENT_W) + sc(SEGMENT_GAP)) * segment_count - sc(SEGMENT_GAP)
        + sc(BAR_RIGHT_MARGIN)
        + sc(text_width)
}

fn draw_usage_bar(
    hdc: HDC,
    bar_x: i32,
    y: i32,
    segment_count: i32,
    percent: f64,
    text: &str,
    accent: &Color,
    track: &Color,
    text_color: &Color,
    text_width: i32,
) {
    let seg_w = sc(SEGMENT_W);
    let seg_h = sc(SEGMENT_H);
    let seg_gap = sc(SEGMENT_GAP);
    let bar_width = segment_count * (seg_w + seg_gap) - seg_gap;
    let corner_r = seg_h / 2;

    unsafe {
        // Loading/error labels have no percentage; don't imply a full battery.
        let percent_clamped = if text.contains('%') {
            percent.clamp(0.0, 100.0)
        } else {
            0.0
        };
        let bar_rect = RECT {
            left: bar_x,
            top: y,
            right: bar_x + bar_width,
            bottom: y + seg_h,
        };
        draw_rounded_rect(hdc, &bar_rect, track, corner_r);

        let fill_width = (bar_width as f64 * percent_clamped / 100.0).round() as i32;
        if fill_width > 0 {
            let fill_rect = RECT {
                left: bar_x,
                top: y,
                right: bar_x + fill_width,
                bottom: y + seg_h,
            };
            let rgn = CreateRoundRectRgn(
                bar_rect.left,
                bar_rect.top,
                bar_rect.right + 1,
                bar_rect.bottom + 1,
                corner_r * 2,
                corner_r * 2,
            );
            let _ = SelectClipRgn(hdc, rgn);
            let brush = CreateSolidBrush(COLORREF(accent.to_colorref()));
            FillRect(hdc, &fill_rect, brush);
            let _ = DeleteObject(brush);
            let _ = SelectClipRgn(hdc, HRGN::default());
            let _ = DeleteObject(rgn);
        }

        let text_x = bar_x + bar_width + sc(BAR_RIGHT_MARGIN);
        let text_width_px = sc(text_width);
        if !draw_widget_text(hdc, text, text_x, y, text_width_px, seg_h, *text_color) {
            let mut text_wide: Vec<u16> = text.encode_utf16().collect();
            let mut text_rect = RECT {
                left: text_x,
                top: y,
                right: text_x + text_width_px,
                bottom: y + seg_h,
            };
            let _ = SetTextColor(hdc, COLORREF(text_color.to_colorref()));
            let _ = DrawTextW(
                hdc,
                &mut text_wide,
                &mut text_rect,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
        }
    }
}

fn draw_rounded_rect(hdc: HDC, rect: &RECT, color: &Color, radius: i32) {
    unsafe {
        let brush = CreateSolidBrush(COLORREF(color.to_colorref()));
        let rgn = CreateRoundRectRgn(
            rect.left,
            rect.top,
            rect.right + 1,
            rect.bottom + 1,
            radius * 2,
            radius * 2,
        );
        let _ = FillRgn(hdc, rgn, brush);
        let _ = DeleteObject(rgn);
        let _ = DeleteObject(brush);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_gauges_draw_blue_and_zero_quota_text_on_both_themes() {
        // Paint into a private memory bitmap. No app window, desktop capture,
        // system theme changes, credentials or network are involved.
        fn luminance(color: Color) -> f64 {
            let linear = |v: u8| {
                let c = v as f64 / 255.;
                if c <= 0.04045 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * linear(color.r) + 0.7152 * linear(color.g) + 0.0722 * linear(color.b)
        }
        for dark in [true, false] {
            let blue = codex_pace_color(pace::Level::Surplus, dark).unwrap();
            let red = codex_pace_color(pace::Level::Warning, dark).unwrap();
            let track = Color::from_hex(if dark { "#444444" } else { "#AAAAAA" });
            let bg = Color::from_hex(if dark { "#1C1C1C" } else { "#F3F3F3" });
            let (a, b) = (luminance(blue), luminance(bg));
            let ratio = (a.max(b) + 0.05) / (a.min(b) + 0.05);
            println!("dark={dark} blue contrast {ratio:.2}");
            assert!(ratio >= 4.5 && blue.b > blue.g && blue.g > blue.r);
            assert_ne!(blue.to_colorref(), codex_accent_color(dark).to_colorref());
            unsafe {
                let dc = CreateCompatibleDC(HDC::default());
                let bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: 300,
                        biHeight: -60,
                        biPlanes: 1,
                        biBitCount: 32,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut bits = std::ptr::null_mut();
                let bitmap =
                    CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
                let old = SelectObject(dc, bitmap);
                let _ = SetBkMode(dc, TRANSPARENT);
                for (y, value, text, level) in [
                    (0, 50., "50%", pace::Level::Surplus),
                    (20, 0., "0%", pace::Level::Warning),
                    (40, 0., "--", pace::Level::Pending),
                ] {
                    draw_row(
                        dc,
                        0,
                        y,
                        dark,
                        &bg,
                        "5h",
                        0.,
                        "",
                        value,
                        text,
                        level,
                        0.,
                        "",
                        false,
                        true,
                        false,
                        &claude_accent_color(),
                        &codex_accent_color(dark),
                        &antigravity_accent_color(),
                        &track,
                        LABEL_WIDTH,
                        TEXT_WIDTH,
                    );
                }
                let x = sc(LABEL_WIDTH) + sc(LABEL_RIGHT_MARGIN);
                assert_eq!(GetPixel(dc, x + 20, 6).0, blue.to_colorref());
                assert_eq!(GetPixel(dc, x + 80, 6).0, track.to_colorref());
                for y in [26, 46] {
                    assert_eq!(GetPixel(dc, x + 20, y).0, track.to_colorref());
                }
                let start = x + model_usage_width(SEGMENT_COUNT, 0);
                for (y, color) in [(0, blue), (20, red)] {
                    assert!((y..y + SEGMENT_H).any(|row| (start..start + TEXT_WIDTH)
                        .any(|col| GetPixel(dc, col, row).0 == color.to_colorref())));
                }
                SelectObject(dc, old);
                let _ = DeleteObject(bitmap);
                let _ = DeleteDC(dc);
            }
        }
    }

    #[test]
    fn tray_clicks_and_monitor_restore_have_separate_messages() {
        let messages = [
            WM_APP_USAGE_UPDATED,
            WM_APP_UPDATE_CHECK_COMPLETE,
            WM_APP_TRAY,
            WM_APP_RESTORE_TASKBAR_ORDER,
        ];
        assert_eq!(BTreeSet::from(messages).len(), messages.len());
    }

    #[test]
    fn missing_window_has_no_fill_and_preserves_alert_key() {
        assert_eq!(usage_percent_for_display(LanguageId::Japanese, None), 0.0);
        let original = BTreeSet::from(["codex:session:2000000000".to_string()]);
        let mut notified = original.clone();
        let mut alerts = Vec::new();
        append_quota_alert(
            &mut alerts,
            &mut notified,
            20,
            LanguageId::Japanese,
            tray_icon::TrayIconKind::Codex,
            "codex",
            "Codex",
            UsageWindowKind::Session,
            "5h",
            &crate::models::UsageSection::default(),
            UNIX_EPOCH,
            UNIX_EPOCH,
        );
        assert!(alerts.is_empty());
        assert_eq!(notified, original);
    }

    #[test]
    fn widget_gauge_and_text_both_show_remaining() {
        for language in [
            LanguageId::Japanese,
            LanguageId::English,
            LanguageId::SimplifiedChinese,
        ] {
            for (used, remaining) in [(0.0, 100.0), (25.0, 75.0), (100.0, 0.0)] {
                assert_eq!(usage_percent_for_display(language, Some(used)), remaining);
                let section = crate::models::UsageSection {
                    percentage: Some(used),
                    resets_at: None,
                };
                let text = poller::format_line(
                    &section,
                    language.strings(),
                    language == LanguageId::SimplifiedChinese,
                    poller::UsageWindowKind::Session,
                );
                assert!(text.contains(&format!("{remaining:.0}%")));
            }
        }
    }

    #[test]
    fn cjk_text_prefers_japanese_ui_families() {
        assert_eq!(
            font_family_candidates("5h 42%"),
            &["Segoe UI Variable", "Segoe UI"]
        );
        assert_eq!(
            font_family_candidates("5時間 42%"),
            &["Yu Gothic UI", "Meiryo UI", "Segoe UI"]
        );
    }

    #[test]
    fn service_tooltip_combines_visible_quota_rows() {
        assert_eq!(
            service_tooltip(
                "Codex",
                "剩余13% 19:04重置",
                "剩余86% 07/18重置",
                true,
                true
            ),
            "Codex: 5h 剩余13% 19:04重置 | 7d 剩余86% 07/18重置"
        );
        assert_eq!(
            service_tooltip("Claude Code", "13%", "86%", false, true),
            "Claude Code: 7d 86%"
        );
    }

    #[test]
    fn unavailable_claude_cli_has_an_explicit_menu_label() {
        assert_eq!(
            claude_code_menu_label(
                LanguageId::SimplifiedChinese.strings(),
                LanguageId::SimplifiedChinese,
                false,
            ),
            "Claude Code（需登录 CLI）"
        );
        assert_eq!(
            claude_code_menu_label(LanguageId::English.strings(), LanguageId::English, true),
            "Claude Code"
        );
    }

    fn preferred_index<'a>(ids: impl Iterator<Item = &'a str>, desired: &str) -> Option<usize> {
        monitor_choice(ids, desired, false).0
    }

    #[test]
    fn unplugged_twin_is_not_replaced_by_its_sibling_after_restart() {
        let (index, strict) = monitor_choice([RETURNED, SAVED].into_iter(), SAVED, false);
        assert_eq!((index, strict), (Some(1), true));
        let settings = SettingsFile {
            taskbar_monitor_id: Some(SAVED.into()),
            taskbar_exact_only: strict,
            ..Default::default()
        };
        let restored: SettingsFile =
            serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(
            monitor_choice(
                [OTHER, RETURNED].into_iter(),
                SAVED,
                restored.taskbar_exact_only
            ),
            (None, true)
        );
        assert_eq!(
            monitor_choice([SAVED].into_iter(), SAVED, true),
            (Some(0), true)
        );
    }

    const SAVED: &str = r"MONITOR\ACR0469\{4d36e96e-e325-11ce-bfc1-08002be10318}\0003";
    const OTHER: &str = r"MONITOR\ACR0609\{4d36e96e-e325-11ce-bfc1-08002be10318}\0002";
    const RETURNED: &str = r"MONITOR\ACR0469\{4d36e96e-e325-11ce-bfc1-08002be10318}\0004";

    #[test]
    fn monitor_selection_survives_reorder_and_instance_change() {
        assert_eq!(
            preferred_index(["MONITOR-B", "MONITOR-A"].into_iter(), "MONITOR-A"),
            Some(1)
        );
        assert_eq!(preferred_index([OTHER].into_iter(), SAVED), None);
        assert_eq!(
            preferred_index([OTHER, RETURNED].into_iter(), SAVED),
            Some(1)
        );
        assert_eq!(
            preferred_index([RETURNED, OTHER].into_iter(), SAVED),
            Some(0)
        );
        assert_eq!(
            preferred_index([RETURNED].into_iter(), &SAVED.to_ascii_lowercase()),
            Some(0)
        );
    }

    #[test]
    fn duplicate_models_require_an_exact_unambiguous_id() {
        let twin = SAVED.replace("0003", "0005");
        assert_eq!(preferred_index([RETURNED, &twin].into_iter(), SAVED), None);
        assert_eq!(
            preferred_index([RETURNED, SAVED].into_iter(), SAVED),
            Some(1)
        );
        assert_eq!(preferred_index([SAVED, SAVED].into_iter(), SAVED), None);
    }

    #[test]
    fn overlapping_taskbars_do_not_permanently_disable_recovery() {
        let (index, strict) = monitor_choice([RETURNED, RETURNED].into_iter(), SAVED, false);
        assert_eq!((index, strict), (None, false));
        assert_eq!(
            monitor_choice([OTHER, RETURNED].into_iter(), SAVED, strict),
            (Some(1), false)
        );
        assert_eq!(
            monitor_choice([SAVED, SAVED].into_iter(), SAVED, false),
            (None, false)
        );
    }

    #[test]
    fn invalid_ids_do_not_match_by_model() {
        for id in [r"\\.\DISPLAY2", r"MONITOR\ACR0469", "Acer KA270H", ""] {
            assert_eq!(preferred_index([RETURNED].into_iter(), id), None);
        }
        assert_eq!(
            monitor_model(&SAVED.replace("ACR0469", "Default_Monitor")),
            None
        );
    }

    #[test]
    fn watchdog_recovers_only_after_two_consistent_observations() {
        let mut pending = None;
        for target in [None, Some(2), None, Some(2), Some(3)] {
            assert!(!stable_target(&mut pending, target));
        }
        assert!(stable_target(&mut pending, Some(3)));
        assert!(!stable_target(&mut pending, None));
    }

    fn test_settings_json(language: &str) -> String {
        format!(
            r#"{{
  "tray_offset": 321,
  "taskbar_index": 1,
  "poll_interval_ms": 60000,
  "language": "{language}",
  "widget_visible": true,
  "show_claude_code": false,
  "show_codex": true,
  "show_antigravity": false
}}"#
        )
    }

    #[test]
    fn old_settings_do_not_enable_statistics_or_create_a_worker() {
        let mut config = normalize_settings(serde_json::from_str("{}").unwrap());
        assert!(!config.statistics.enabled);
        let stats = statistics::Statistics::new(config.statistics);
        assert!(stats.collector.is_none());
        config.statistics.enabled = true;
        config.statistics.days = 7;
        let saved = serde_json::to_vec(&config).unwrap();
        let reloaded: SettingsFile = serde_json::from_slice(&saved).unwrap();
        assert_eq!(reloaded.statistics, config.statistics);
        assert!(!reloaded.allow_model_calls);
    }

    #[test]
    fn t12_font_comparison_never_inherits_collection_or_overwrites_normal_settings() {
        let normal = PathBuf::from("settings.json");
        assert_ne!(renderer_settings_path(normal.clone(), true), normal);
        assert_eq!(renderer_settings_path(normal.clone(), false), normal);
        let mut config = SettingsFile::default();
        config.statistics.enabled = true;
        assert!(!renderer_settings(config, true).statistics.enabled);
    }

    #[test]
    fn t12_failed_settings_write_preserves_previous_file_and_reports_failure() {
        let base = std::env::temp_dir().join(format!(
            "codex-usage-atomic-test-{}-{}",
            std::process::id(),
            usage_statistics::now()
        ));
        let path = base.join("settings.json");
        let mut config = SettingsFile::default();
        config.statistics.enabled = true;
        write_settings(&path, &config).unwrap();
        let original = std::fs::metadata(&path).unwrap().permissions();
        let mut locked = original.clone();
        locked.set_readonly(true);
        std::fs::set_permissions(&path, locked).unwrap();
        config.statistics.enabled = false;
        assert!(write_settings(&path, &config).is_err());
        assert!(
            serde_json::from_slice::<SettingsFile>(&std::fs::read(&path).unwrap())
                .unwrap()
                .statistics
                .enabled
        );
        std::fs::set_permissions(&path, original).unwrap();
        write_settings(&path, &config).unwrap();
        assert!(
            !serde_json::from_slice::<SettingsFile>(&std::fs::read(&path).unwrap())
                .unwrap()
                .statistics
                .enabled
        );
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(base).unwrap();
    }

    #[test]
    fn model_execution_defaults_off_for_existing_settings_and_round_trips() {
        assert!(!SettingsFile::default().allow_model_calls);
        let mut settings: SettingsFile = serde_json::from_str(&test_settings_json("ja")).unwrap();
        assert!(!settings.allow_model_calls);
        settings.allow_model_calls = true;
        let roundtrip: SettingsFile =
            serde_json::from_slice(&serde_json::to_vec(&settings).unwrap()).unwrap();
        assert!(roundtrip.allow_model_calls);
        assert_eq!(roundtrip.language, settings.language);
        assert_eq!(default_poll_interval(), 900_000);
    }

    #[test]
    fn loads_legacy_settings_when_new_path_is_missing() {
        let base = std::env::temp_dir().join(format!(
            "codex-usage-settings-test-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        let current = base.join("CodexUsage").join("settings.json");
        let legacy = base.join("ClaudeCodeUsageMonitor").join("settings.json");
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, test_settings_json("zh-CN")).unwrap();

        let (settings, migrated) = load_settings_from_paths(&current, &legacy).unwrap();

        assert!(migrated);
        assert_eq!(settings.tray_offset, 321);
        assert_eq!(settings.poll_interval_ms, 60_000);
        assert_eq!(settings.language.as_deref(), Some("zh-CN"));
        assert!(settings.show_codex);
        assert!(!settings.show_claude_code);
        assert!(settings.show_session_window);
        assert!(settings.show_weekly_window);
        assert_eq!(settings.alert_threshold_percent, 0);
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn new_settings_take_precedence_over_legacy_settings() {
        let base = std::env::temp_dir().join(format!(
            "codex-usage-settings-precedence-test-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        let current = base.join("CodexUsage").join("settings.json");
        let legacy = base.join("ClaudeCodeUsageMonitor").join("settings.json");
        std::fs::create_dir_all(current.parent().unwrap()).unwrap();
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&current, test_settings_json("en")).unwrap();
        std::fs::write(&legacy, test_settings_json("zh-CN")).unwrap();

        let (settings, migrated) = load_settings_from_paths(&current, &legacy).unwrap();

        assert!(!migrated);
        assert_eq!(settings.language.as_deref(), Some("en"));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn startup_migration_only_writes_when_legacy_exists_without_current_entry() {
        assert!(should_write_migrated_startup(true, false));
        assert!(!should_write_migrated_startup(false, false));
        assert!(!should_write_migrated_startup(true, true));
        assert!(!should_write_migrated_startup(false, true));
    }

    #[test]
    fn displays_distinct_transient_error_categories() {
        assert_eq!(
            poll_error_display_label(
                poller::PollError::NetworkUnavailable,
                LanguageId::SimplifiedChinese,
            ),
            "网络"
        );
        assert_eq!(
            poll_error_display_label(
                poller::PollError::RateLimited,
                LanguageId::SimplifiedChinese,
            ),
            "限流"
        );
        assert_eq!(
            poll_error_display_label(poller::PollError::ServerError, LanguageId::English),
            "5XX"
        );
        assert_eq!(
            poll_error_display_label(poller::PollError::RequestFailed, LanguageId::English),
            "ERR"
        );
    }

    #[test]
    fn normalizes_usage_display_and_alert_settings() {
        let settings = normalize_settings(SettingsFile {
            show_session_window: false,
            show_weekly_window: false,
            alert_threshold_percent: 17,
            notified_quota_windows: vec!["codex:weekly:1".into(), "codex:weekly:1".into()],
            ..SettingsFile::default()
        });

        assert!(settings.show_session_window);
        assert!(!settings.show_weekly_window);
        assert_eq!(settings.alert_threshold_percent, 0);
        assert_eq!(settings.notified_quota_windows.len(), 1);
    }

    #[test]
    fn unavailable_claude_cli_is_disabled_without_disabling_codex() {
        for (selected, available, other, expected) in [
            (true, false, false, (false, true, true)),
            (true, false, true, (false, false, true)),
            (true, true, false, (true, false, false)),
            (false, true, true, (false, false, false)),
        ] {
            let (mut claude, mut codex) = (selected, false);
            let changed = apply_claude_code_availability(&mut claude, &mut codex, other, available);
            assert_eq!((claude, codex, changed), expected);
        }
    }

    #[test]
    fn formats_precise_local_reset_time() {
        let local = SYSTEMTIME {
            wYear: 2026,
            wMonth: 7,
            wDay: 17,
            wHour: 18,
            wMinute: 30,
            ..Default::default()
        };
        assert_eq!(format_local_system_time(local), "2026-07-17 18:30");
        assert_eq!(format_precise_reset_time(None), None);
    }

    #[test]
    fn expired_or_undated_low_balance_does_not_replace_a_known_notification() {
        let now = UNIX_EPOCH + Duration::from_secs(2_000_000_000);
        let original = BTreeSet::from(["codex:session:2000000500:20".to_owned()]);
        let mut notified = original.clone();
        let mut alerts = Vec::new();
        for deadline in [None, Some(now), Some(now - Duration::from_secs(120))] {
            append_quota_alert(
                &mut alerts,
                &mut notified,
                20,
                LanguageId::Japanese,
                tray_icon::TrayIconKind::Codex,
                "codex",
                "Codex",
                UsageWindowKind::Session,
                "5h",
                &crate::models::UsageSection::new(Some(100.), deadline),
                now,
                now,
            );
        }
        assert!(alerts.is_empty());
        assert_eq!(notified, original);
    }

    fn notify_session(
        notified: &mut BTreeSet<String>,
        threshold: u8,
        remaining: f64,
        reset: Option<u64>,
    ) -> bool {
        let mut alerts = Vec::new();
        append_quota_alert(
            &mut alerts,
            notified,
            threshold,
            LanguageId::Japanese,
            tray_icon::TrayIconKind::Codex,
            "codex",
            "Codex",
            UsageWindowKind::Session,
            "5h",
            &crate::models::UsageSection::new(
                Some(100. - remaining),
                reset.map(|t| UNIX_EPOCH + Duration::from_secs(t)),
            ),
            UNIX_EPOCH,
            UNIX_EPOCH,
        );
        !alerts.is_empty()
    }

    #[test]
    fn a_new_codex_account_retires_only_its_own_alerts_even_without_history() {
        let original = SettingsFile {
            alert_threshold_percent: 20,
            codex_alert_account: CodexAccount::from_id(Some("example-account-a")),
            notified_quota_windows: vec![
                "codex:session:3000:20".into(),
                "codex:weekly:7000:10".into(),
                "claude:session:3000:20".into(),
                "antigravity:weekly:7000:10".into(),
            ],
            ..SettingsFile::default()
        };
        let json = serde_json::to_string(&original).unwrap();
        assert!(!json.contains("example-account-a"));
        let saved: SettingsFile = serde_json::from_str(&json).unwrap();
        let mut notified = saved.notified_quota_windows.into_iter().collect();
        let mut owner = saved.codex_alert_account;
        for account in [None, original.codex_alert_account] {
            update_codex_alert_scope(
                &mut notified,
                &mut owner,
                account,
                &pace::CycleChanges::default(),
            );
            assert!(!notify_session(&mut notified, 20, 5., Some(3000)));
            assert_eq!(notified.len(), 4);
        }
        let next = CodexAccount::from_id(Some("example-account-b"));
        update_codex_alert_scope(
            &mut notified,
            &mut owner,
            next,
            &pace::CycleChanges::default(),
        );
        assert_eq!(owner, next);
        assert_eq!(notified.len(), 2);
        assert!(notified.contains("claude:session:3000:20"));
        assert!(notified.contains("antigravity:weekly:7000:10"));
        assert!(notify_session(&mut notified, 20, 5., Some(3000)));
        notified.insert("codex:weekly:7000:20".into());
        let cycle = pace::CycleChanges {
            session: true,
            ..Default::default()
        };
        update_codex_alert_scope(&mut notified, &mut owner, next, &cycle);
        assert!(notified.contains("codex:weekly:7000:20"));
        assert!(notify_session(&mut notified, 20, 5., Some(3000)));
    }

    #[test]
    fn alert_thresholds_are_independent_for_one_cycle_even_after_a_restart() {
        let mut notified = BTreeSet::from(["claude:weekly:4000:20".to_owned()]);
        assert!(notify_session(&mut notified, 20, 20., None));
        assert!(!notify_session(&mut notified, 10, 15., Some(3000)));
        assert!(notified.contains("codex:session:3000:20"));
        assert!(!notify_session(&mut notified, 20, 15., Some(3000)));
        assert!(notify_session(&mut notified, 10, 10., None));
        assert!(!notify_session(&mut notified, 20, 10., Some(3000)));
        assert!(!notify_session(&mut notified, 0, 0., Some(3000)));
        let settings = SettingsFile {
            alert_threshold_percent: 20,
            notified_quota_windows: notified.into_iter().collect(),
            ..SettingsFile::default()
        };
        let json = serde_json::to_vec(&settings).unwrap();
        let saved = normalize_settings(serde_json::from_slice(&json).unwrap());
        let mut notified = saved.notified_quota_windows.into_iter().collect();
        for threshold in [20, 10] {
            assert!(!notify_session(&mut notified, threshold, 5., Some(3000)));
        }
        assert!(notify_session(&mut notified, 20, 5., Some(6000)));
        assert!(notify_session(&mut notified, 10, 5., Some(6000)));
        assert!(notified.contains("claude:weekly:4000:20"));
        assert_eq!(notified.len(), 3);
    }

    #[test]
    fn unknown_deadline_promotes_all_thresholds_without_repeating_an_alert() {
        let mut notified = BTreeSet::new();
        for threshold in [20, 10] {
            assert!(notify_session(&mut notified, threshold, 9., None));
            assert!(!notify_session(&mut notified, threshold, 9., None));
        }
        for threshold in [20, 10] {
            assert!(!notify_session(&mut notified, threshold, 9., Some(5000)));
            assert!(notified.contains(&format!("codex:session:5000:{threshold}")));
        }
        assert_eq!(notified.len(), 2);
    }

    #[test]
    fn an_unknown_deadline_cannot_suppress_alerts_after_sleep_into_a_new_cycle() {
        let hour = 3600;
        let mut notified = BTreeSet::new();
        assert!(notify_session(&mut notified, 20, 18., None));
        let saved = serde_json::to_vec(&notified).unwrap();
        let mut notified = serde_json::from_slice(&saved).unwrap();
        let at = UNIX_EPOCH + Duration::from_secs(6 * hour);
        let mut alerts = Vec::new();
        for _ in 0..2 {
            append_quota_alert(
                &mut alerts,
                &mut notified,
                20,
                LanguageId::Japanese,
                tray_icon::TrayIconKind::Codex,
                "codex",
                "Codex",
                UsageWindowKind::Session,
                "5h",
                &crate::models::UsageSection::new(
                    Some(85.),
                    Some(UNIX_EPOCH + Duration::from_secs(8 * hour)),
                ),
                at,
                at,
            );
        }
        assert_eq!(alerts.len(), 1);
        assert_eq!(
            notified,
            BTreeSet::from(["codex:session:28800:20".to_owned()])
        );
    }

    #[test]
    fn undated_thresholds_are_scoped_by_their_individual_observation_times() {
        let hour = 3600;
        let mut notified = BTreeSet::new();
        let mut record = |level, at, deadline| {
            record_quota_alert(
                &mut notified,
                "codex:session:",
                deadline,
                at,
                5 * hour,
                Some(level),
            )
        };
        assert!(record(20, 0, None));
        assert!(record(10, 3 * hour, None));
        // Reset at hour 7 implies a cycle starting at hour 2.
        assert!(record(20, 4 * hour, Some(7 * hour)));
        assert!(!record(10, 4 * hour, Some(7 * hour)));
        assert!(!record(20, 4 * hour, None));
        assert!(record(20, 8 * hour, None));
        assert!(!record(20, 12 * hour, None));
        assert!(record(20, 13 * hour, None));
    }

    #[test]
    fn legacy_alerts_migrate_to_the_saved_threshold() {
        for reset in ["unknown", "5000"] {
            let settings = normalize_settings(SettingsFile {
                alert_threshold_percent: 20,
                notified_quota_windows: vec![format!("codex:session:{reset}")],
                ..SettingsFile::default()
            });
            let mut notified = settings.notified_quota_windows.into_iter().collect();
            assert!(!notify_session(&mut notified, 20, 5., Some(5000)));
            assert!(notify_session(&mut notified, 10, 5., Some(5000)));
        }
    }

    #[test]
    fn low_quota_alert_is_deduplicated_until_reset_window_changes() {
        let mut alerts = Vec::new();
        let mut notified = BTreeSet::new();
        let first_reset = UNIX_EPOCH + Duration::from_secs(2_000_000_000);
        let first = crate::models::UsageSection {
            percentage: Some(85.0),
            resets_at: Some(first_reset),
        };

        append_quota_alert(
            &mut alerts,
            &mut notified,
            20,
            LanguageId::SimplifiedChinese,
            tray_icon::TrayIconKind::Codex,
            "codex",
            "Codex",
            UsageWindowKind::Session,
            "5小时",
            &first,
            UNIX_EPOCH,
            UNIX_EPOCH,
        );
        append_quota_alert(
            &mut alerts,
            &mut notified,
            20,
            LanguageId::SimplifiedChinese,
            tray_icon::TrayIconKind::Codex,
            "codex",
            "Codex",
            UsageWindowKind::Session,
            "5小时",
            &first,
            UNIX_EPOCH,
            UNIX_EPOCH,
        );
        assert_eq!(alerts.len(), 1);
        assert!(alerts[0].message.contains("仅剩 15%"));

        let next = crate::models::UsageSection {
            percentage: Some(90.0),
            resets_at: Some(first_reset + Duration::from_secs(18_000)),
        };
        append_quota_alert(
            &mut alerts,
            &mut notified,
            20,
            LanguageId::SimplifiedChinese,
            tray_icon::TrayIconKind::Codex,
            "codex",
            "Codex",
            UsageWindowKind::Session,
            "5小时",
            &next,
            UNIX_EPOCH,
            UNIX_EPOCH,
        );
        assert_eq!(alerts.len(), 2);
        assert_eq!(notified.len(), 1);
    }
}
