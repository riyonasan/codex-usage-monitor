//! Passive, widget-local hover. It has no focus, timer or worker of its own.
use super::*;
use std::cell::{Cell, RefCell};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TrackMouseEvent, TME_CANCEL, TME_HOVER, TME_LEAVE, TRACKMOUSEEVENT,
};

pub(super) const HOVER: u32 = 0x02A1;
pub(super) const LEAVE: u32 = 0x02A3;

thread_local! {
    static TRACKING: Cell<bool>=const{Cell::new(false)};
    static POPUP: RefCell<Option<Popup>>=const{RefCell::new(None)};
}

struct Popup {
    window: HWND,
    text: String,
    font: HFONT,
    dark: bool,
}
impl Drop for Popup {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.window);
            let _ = DeleteObject(self.font);
        }
    }
}

fn tracking(hwnd: HWND, cancel: bool) -> bool {
    let mut flags = TME_LEAVE | TME_HOVER;
    if cancel {
        flags |= TME_CANCEL;
    }
    let mut event = TRACKMOUSEEVENT {
        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: flags,
        hwndTrack: hwnd,
        dwHoverTime: 400,
    };
    unsafe { TrackMouseEvent(&mut event).is_ok() }
}

pub(super) fn track(hwnd: HWND) {
    if TRACKING.get() {
        return;
    }
    let active = lock_state().as_ref().is_some_and(|s| {
        s.widget_visible
            && s.show_codex
            && (s.statistics.options.enabled || s.statistics.options.show_efficiency)
    });
    if active && tracking(hwnd, false) {
        TRACKING.set(true);
    }
}

pub(super) fn dismiss(hwnd: HWND) {
    if TRACKING.replace(false) {
        tracking(hwnd, true);
    }
    drop(POPUP.take());
}

pub(super) fn refresh(hwnd: HWND) {
    if POPUP.with_borrow(Option::is_some) {
        show(hwnd);
    }
}

fn place(anchor: RECT, work: RECT, w: i32, h: i32, gap: i32) -> RECT {
    let width = w.min((work.right - work.left).max(1));
    let height = h.min((work.bottom - work.top).max(1));
    let left = (anchor.left + (anchor.right - anchor.left - width) / 2)
        .clamp(work.left, (work.right - width).max(work.left));
    let above = anchor.top - height - gap;
    let below = anchor.bottom + gap;
    let top = if above >= work.top || below + height > work.bottom {
        above
    } else {
        below
    }
    .clamp(work.top, (work.bottom - height).max(work.top));
    RECT {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

pub(super) fn show(hwnd: HWND) {
    if !TRACKING.get() {
        return;
    }
    let content = lock_state()
        .as_ref()
        .filter(|s| s.widget_visible && !s.dragging)
        .and_then(|s| statistics::details(s).map(|text| (text, s.is_dark)));
    let Some((text, dark)) = content else {
        dismiss(hwnd);
        return;
    };
    if POPUP.with_borrow(|p| p.as_ref().is_some_and(|p| p.text == text && p.dark == dark)) {
        return;
    }
    drop(POPUP.take());
    unsafe {
        let mut anchor = RECT::default();
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetWindowRect(hwnd, &mut anchor).is_err()
            || !GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info)
                .as_bool()
        {
            return;
        }
        let Ok(module) = GetModuleHandleW(PCWSTR::null()) else {
            return;
        };
        let name = windows::core::w!("CodexUsageEfficiencyHover");
        static REGISTERED: OnceLock<bool> = OnceLock::new();
        if !*REGISTERED.get_or_init(|| {
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: HINSTANCE(module.0),
                lpszClassName: name,
                ..Default::default()
            }) != 0
        }) {
            return;
        }
        let dc = GetDC(hwnd);
        if dc.is_invalid() {
            return;
        }
        let font = CreateFontW(
            sc(-14),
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
            windows::core::w!("Yu Gothic UI"),
        );
        let old = SelectObject(dc, font);
        let work = info.rcWork;
        let mut bounds = RECT {
            right: sc(460).min((work.right - work.left - sc(28)).max(1)),
            ..Default::default()
        };
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        DrawTextW(
            dc,
            &mut wide,
            &mut bounds,
            DT_CALCRECT | DT_WORDBREAK | DT_NOPREFIX,
        );
        SelectObject(dc, old);
        ReleaseDC(hwnd, dc);
        let rect = place(
            anchor,
            work,
            bounds.right + sc(28),
            bounds.bottom + sc(22),
            sc(6),
        );
        let Ok(window) = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TRANSPARENT,
            name,
            PCWSTR::null(),
            WS_POPUP,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            HWND::default(),
            HMENU::default(),
            HINSTANCE(module.0),
            None,
        ) else {
            let _ = DeleteObject(font);
            return;
        };
        POPUP.replace(Some(Popup {
            window,
            text,
            font,
            dark,
        }));
        let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
        let _ = UpdateWindow(window);
    }
}

unsafe fn paint(window: HWND, dc: HDC) {
    POPUP.with_borrow(|p| {
        let Some(p) = p.as_ref() else { return };
        let mut rect = RECT::default();
        if GetClientRect(window, &mut rect).is_err() {
            return;
        }
        let (bg, border, fg) = if p.dark {
            ("#242424", "#666666", "#F5F5F5")
        } else {
            ("#FCFCFC", "#B0B0B0", "#202020")
        };
        let color = |v: &str| COLORREF(Color::from_hex(v).to_colorref());
        let brush = CreateSolidBrush(color(bg));
        FillRect(dc, &rect, brush);
        let _ = DeleteObject(brush);
        let brush = CreateSolidBrush(color(border));
        FrameRect(dc, &rect, brush);
        let _ = DeleteObject(brush);
        rect.left += sc(12);
        rect.right -= sc(12);
        rect.top += sc(10);
        rect.bottom -= sc(8);
        let old = SelectObject(dc, p.font);
        let _ = SetBkMode(dc, TRANSPARENT);
        let _ = SetTextColor(dc, color(fg));
        let mut wide: Vec<u16> = p.text.encode_utf16().collect();
        DrawTextW(dc, &mut wide, &mut rect, DT_WORDBREAK | DT_NOPREFIX);
        SelectObject(dc, old);
    });
}

unsafe extern "system" fn procedure(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            paint(hwnd, dc);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_ERASEBKGND => LRESULT(1),
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn t16_hover_fits_work_area_on_all_edges_and_negative_monitors() {
        for scale in [1, 2, 3] {
            for left in [-1920, 0, 1920] {
                let area = RECT {
                    left,
                    top: -240,
                    right: left + 1600,
                    bottom: 660,
                };
                for x in [left - 30, left + 800, left + 1550] {
                    for y in [-286, 660] {
                        let widget = RECT {
                            left: x,
                            top: y,
                            right: x + 250,
                            bottom: y + 46,
                        };
                        let rect = place(widget, area, 460 * scale, 185 * scale, 6 * scale);
                        assert!(
                            rect.left >= left
                                && rect.right <= area.right
                                && rect.top >= area.top
                                && rect.bottom <= area.bottom
                        );
                        assert!(rect.bottom <= widget.top || rect.top >= widget.bottom);
                    }
                }
            }
        }
    }
}
