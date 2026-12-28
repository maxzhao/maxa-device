// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.
// Adapted for Maxa Device (Apache-2.0) from trycua/cua libs/cua-driver
// @ ad1db71136ee4dcdf7e3e1b9b1ba4393582befe5.
// Background-first UIA/HWND delivery ladder, bounded effect verification,
// and UIA MenuItem background-first menu traversal (replaces os/menu.rs).

use super::{
    capture,
    control::Coordinator,
    cua_compat::{
        diff_fraction_rgba, is_chromium_window_class, is_winforms_class, pack_lparam_xy,
        ActionOutcome, DeliveryMode, DeliveryUsed, MENU_MAX_DEPTH,
    },
    input::Input,
    logic,
};
use serde_json::json;
use std::time::{Duration, Instant};
use windows::{
    core::BSTR,
    Win32::{
        Foundation::{HWND as ComHwnd, POINT as ComPoint},
        UI::Accessibility::*,
    },
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::ScreenToClient,
    Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY},
    System::Threading::{
        AttachThreadInput, GetCurrentProcess, GetCurrentThreadId, OpenProcess, OpenProcessToken,
        PROCESS_QUERY_LIMITED_INFORMATION,
    },
    UI::WindowsAndMessaging::*,
};

const WM_KEYDOWN: u32 = 0x0100;
const WM_KEYUP: u32 = 0x0101;
const WM_LBUTTONDOWN: u32 = 0x0201;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_LBUTTONDBLCLK: u32 = 0x0203;
const WM_RBUTTONDOWN: u32 = 0x0204;
const WM_RBUTTONUP: u32 = 0x0205;
const WM_MBUTTONDOWN: u32 = 0x0207;
const WM_MBUTTONUP: u32 = 0x0208;
const WM_MOUSEWHEEL: u32 = 0x020A;
const WM_MOUSEHWHEEL: u32 = 0x020E;
const EM_REPLACESEL: u32 = 0x00C2;
const EM_SETSEL: u32 = 0x00B1;
const WM_GETTEXTLENGTH: u32 = 0x000E;
const WM_GETTEXT: u32 = 0x000D;

pub enum BgAttempt {
    Done(ActionOutcome),
    Unavailable { code: &'static str, reason: String },
}

pub fn hwnd_class(hwnd: HWND) -> String {
    unsafe {
        let mut buf = [0u16; 256];
        let n = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }
}

pub fn hwnd_title(hwnd: HWND) -> String {
    unsafe {
        let mut buf = [0u16; 512];
        let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }
}

pub fn hwnd_pid(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    pid
}

pub fn hwnd_rect(hwnd: HWND) -> Option<[i32; 4]> {
    unsafe {
        let mut r: RECT = std::mem::zeroed();
        if IsWindow(hwnd) == 0 || GetWindowRect(hwnd, &mut r) == 0 {
            None
        } else {
            Some([r.left, r.top, r.right, r.bottom])
        }
    }
}

pub fn validate_target_hwnd(hwnd_raw: u64) -> Result<HWND, String> {
    if hwnd_raw == 0 {
        return Err("STALE_HWND: hwnd must be non-zero".into());
    }
    let hwnd = hwnd_raw as usize as HWND;
    unsafe {
        if IsWindow(hwnd) == 0 {
            return Err("STALE_HWND: target window no longer exists".into());
        }
    }
    Ok(hwnd)
}

pub fn root_hwnd_at(p: [i32; 2]) -> Option<HWND> {
    unsafe {
        let h = WindowFromPoint(POINT { x: p[0], y: p[1] });
        if h.is_null() {
            return None;
        }
        let root = GetAncestor(h, GA_ROOT);
        if root.is_null() {
            Some(h)
        } else {
            Some(root)
        }
    }
}

/// Best-effort UIPI check: returns true if `target_hwnd` belongs to an elevated
/// process while the current worker is non-elevated.
pub fn is_elevation_blocked(target_hwnd: HWND) -> bool {
    unsafe fn process_elevated(handle: HANDLE) -> Option<bool> {
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(handle, TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            (&mut elev as *mut TOKEN_ELEVATION).cast(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        );
        CloseHandle(token);
        if ok != 0 {
            Some(elev.TokenIsElevated != 0)
        } else {
            None
        }
    }
    unsafe {
        let self_elev = process_elevated(GetCurrentProcess()).unwrap_or(false);
        if self_elev {
            return false;
        }
        let pid = hwnd_pid(target_hwnd);
        if pid == 0 {
            return false;
        }
        let proc_handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if proc_handle.is_null() {
            // Access denied on a known PID commonly indicates higher integrity.
            return std::io::Error::last_os_error().raw_os_error() == Some(5);
        }
        let target_elev = process_elevated(proc_handle);
        CloseHandle(proc_handle);
        target_elev == Some(true)
    }
}

/// True when `fg_hwnd` satisfies foreground focus for `target_hwnd` (exact HWND,
/// root ancestor relationship, or same-PID owned popup sharing root owner).
pub fn foreground_matches(target_hwnd: HWND, fg_hwnd: HWND) -> bool {
    if target_hwnd.is_null() || fg_hwnd.is_null() {
        return false;
    }
    unsafe {
        let target_root = GetAncestor(target_hwnd, GA_ROOT);
        let target_root_owner = GetAncestor(target_hwnd, GA_ROOTOWNER);
        let fg_root = GetAncestor(fg_hwnd, GA_ROOT);
        let fg_root_owner = GetAncestor(fg_hwnd, GA_ROOTOWNER);
        super::cua_compat::foreground_matches_target(
            target_hwnd as usize,
            target_root as usize,
            target_root_owner as usize,
            hwnd_pid(target_hwnd),
            fg_hwnd as usize,
            fg_root as usize,
            fg_root_owner as usize,
            hwnd_pid(fg_hwnd),
        )
    }
}

/// Focus `hwnd` (or its top-level root) and verify `GetForegroundWindow()` actually
/// moved to `hwnd`, its root ancestor, or a same-PID owned popup/root owner.
pub fn focus_verified(c: Option<&Coordinator>, hwnd: HWND) -> Result<(), String> {
    unsafe {
        if hwnd.is_null() || IsWindow(hwnd) == 0 {
            return Err("STALE_HWND".into());
        }
        let root = GetAncestor(hwnd, GA_ROOT);
        let activate = if root.is_null() { hwnd } else { root };
        if IsIconic(activate) != 0 {
            ShowWindow(activate, SW_RESTORE);
        }
        let cur_fg = GetForegroundWindow();
        if foreground_matches(hwnd, cur_fg) {
            return Ok(());
        }
        let current = GetCurrentThreadId();
        let foreground = GetWindowThreadProcessId(cur_fg, std::ptr::null_mut());
        let target = GetWindowThreadProcessId(activate, std::ptr::null_mut());
        let mut attached = Vec::new();
        for thread in [foreground, target] {
            if thread != 0
                && thread != current
                && !attached.contains(&thread)
                && AttachThreadInput(current, thread, 1) != 0
            {
                attached.push(thread);
            }
        }
        BringWindowToTop(activate);
        SetForegroundWindow(activate);
        for thread in attached {
            AttachThreadInput(current, thread, 0);
        }
        for _ in 0..20 {
            if foreground_matches(hwnd, GetForegroundWindow()) {
                return Ok(());
            }
            if let Some(coord) = c {
                coord.sleep(Duration::from_millis(50))?;
            } else {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        Err(format!(
            "Windows denied focus to HWND {} (foreground remained HWND {})",
            activate as usize,
            GetForegroundWindow() as usize
        ))
    }
}

/// Restore previous foreground window best-effort after an `auto` foreground escalation.
/// Never steals focus back if takeover occurred.
pub fn restore_foreground_best_effort(c: &Coordinator, prev: HWND, target: HWND) -> bool {
    if prev.is_null() || prev == target || unsafe { IsWindow(prev) } == 0 {
        return false;
    }
    if c.checkpoint().is_err() {
        return false;
    }
    unsafe {
        let cur_fg = GetForegroundWindow();
        if cur_fg == prev {
            return true;
        }
        let _ = SetForegroundWindow(prev);
        for _ in 0..8 {
            if GetForegroundWindow() == prev {
                return true;
            }
            if c.sleep(Duration::from_millis(20)).is_err() {
                return false;
            }
        }
        GetForegroundWindow() == prev
    }
}

/// Lightweight before/after window probe for bounded (`<= 150ms`) effect verification.
pub struct WindowProbe {
    pub hwnd: HWND,
    pub title: String,
    pub rect: Option<[i32; 4]>,
    pub region_pixels: Option<Vec<u8>>,
    pub region_rect: Option<capture::Rect>,
}

impl WindowProbe {
    pub fn capture(hwnd: HWND, point: Option<[i32; 2]>) -> Self {
        let rect = hwnd_rect(hwnd);
        let region_rect = point.and_then(|p| {
            let r = capture::Rect {
                left: p[0] - 24,
                top: p[1] - 24,
                right: p[0] + 24,
                bottom: p[1] + 24,
            };
            rect.and_then(|wr| {
                r.intersect(capture::Rect {
                    left: wr[0],
                    top: wr[1],
                    right: wr[2],
                    bottom: wr[3],
                })
            })
        });
        let region_pixels = region_rect.and_then(|rr| capture::print_window_crop_rgba(hwnd, rr).ok());
        Self {
            hwnd,
            title: hwnd_title(hwnd),
            rect,
            region_pixels,
            region_rect,
        }
    }

    pub fn verify_changed(&self, c: &Coordinator, timeout_ms: u64) -> Option<(&'static str, String)> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.min(150));
        loop {
            let title = hwnd_title(self.hwnd);
            if title != self.title {
                return Some((
                    "window_title_changed",
                    format!("title '{}' -> '{}'", self.title, title),
                ));
            }
            let rect = hwnd_rect(self.hwnd);
            if rect != self.rect {
                return Some(("focus_or_child_changed", "window bounds or existence changed".into()));
            }
            if let (Some(before), Some(rr)) = (&self.region_pixels, self.region_rect) {
                if let Ok(after) = capture::print_window_crop_rgba(self.hwnd, rr) {
                    let frac = diff_fraction_rgba(before, &after);
                    if frac >= 0.02 {
                        return Some((
                            "region_pixels_changed",
                            format!("{:.1}% of local region pixels changed", frac * 100.0),
                        ));
                    }
                }
            }
            if Instant::now() >= deadline {
                return None;
            }
            if c.sleep(Duration::from_millis(30)).is_err() {
                return None;
            }
        }
    }
}

fn uia_element_in_window(
    uia: Option<&IUIAutomation>,
    target_hwnd: HWND,
    p: [i32; 2],
) -> Option<IUIAutomationElement> {
    let uia = uia?;
    let want_pid = hwnd_pid(target_hwnd);
    unsafe {
        if let Ok(el) = uia.ElementFromPoint(ComPoint { x: p[0], y: p[1] }) {
            if el.CurrentProcessId().ok().map(|v| v as u32) == Some(want_pid) {
                return Some(el);
            }
        }
        // Fallback when target_hwnd is occluded: hit-test inside target_hwnd's own UIA subtree.
        let root = uia.ElementFromHandle(ComHwnd(target_hwnd)).ok()?;
        let cond = uia.CreateTrueCondition().ok()?;
        let items = root.FindAll(TreeScope_Descendants, &cond).ok()?;
        let count = items.Length().ok()?.min(400);
        let mut best: Option<(i64, IUIAutomationElement)> = None;
        for i in 0..count {
            let Ok(el) = items.GetElement(i) else { continue };
            let Ok(b) = el.CurrentBoundingRectangle() else { continue };
            if p[0] >= b.left && p[0] < b.right && p[1] >= b.top && p[1] < b.bottom {
                let area = (b.right - b.left) as i64 * (b.bottom - b.top) as i64;
                if area <= 0 {
                    continue;
                }
                if best.as_ref().is_none_or(|(ba, _)| area <= *ba) {
                    best = Some((area, el));
                }
            }
        }
        best.map(|(_, el)| el)
    }
}

fn uia_hwnd(e: &IUIAutomationElement) -> Option<HWND> {
    unsafe {
        let h = e.CurrentNativeWindowHandle().ok()?.0;
        if h.is_null() {
            None
        } else {
            Some(h as HWND)
        }
    }
}

fn child_hwnd_at(root: HWND, p: [i32; 2]) -> HWND {
    unsafe {
        let h = WindowFromPoint(POINT { x: p[0], y: p[1] });
        if !h.is_null() && (h == root || GetAncestor(h, GA_ROOT) == root) {
            return h;
        }
        // Occluded window fallback: walk ChildWindowFromPointEx inside root's own client coords.
        let mut cur = root;
        for _ in 0..8 {
            let mut pt = POINT { x: p[0], y: p[1] };
            if ScreenToClient(cur, &mut pt) == 0 {
                break;
            }
            let next = ChildWindowFromPointEx(cur, pt, CWP_SKIPINVISIBLE | CWP_SKIPDISABLED);
            if next.is_null() || next == cur {
                break;
            }
            cur = next;
        }
        cur
    }
}

fn screen_to_client_lparam(hwnd: HWND, p: [i32; 2]) -> Result<isize, String> {
    let mut pt = POINT { x: p[0], y: p[1] };
    unsafe {
        if ScreenToClient(hwnd, &mut pt) == 0 {
            return Err("ScreenToClient failed".into());
        }
    }
    Ok(pack_lparam_xy(pt.x, pt.y)? as usize as isize)
}

fn read_element_value(e: &IUIAutomationElement) -> Option<String> {
    unsafe {
        if e.CurrentIsPassword().ok()?.as_bool() {
            return None;
        }
        if let Ok(p) = e.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) {
            return p.CurrentValue().ok().map(|s| s.to_string());
        }
        if let Some(hwnd) = uia_hwnd(e) {
            return read_win32_text(hwnd);
        }
        None
    }
}

fn read_win32_text(hwnd: HWND) -> Option<String> {
    unsafe {
        let mut len = 0usize;
        if SendMessageTimeoutW(hwnd, WM_GETTEXTLENGTH, 0, 0, SMTO_ABORTIFHUNG, 300, &mut len) == 0 {
            return None;
        }
        let mut buf = vec![0u16; len.min(200_000) + 1];
        let mut read = 0usize;
        if SendMessageTimeoutW(
            hwnd,
            WM_GETTEXT,
            buf.len(),
            buf.as_mut_ptr() as isize,
            SMTO_ABORTIFHUNG,
            300,
            &mut read,
        ) == 0
        {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..read.min(buf.len())]))
    }
}

fn try_uia_click(c: &Coordinator, e: &IUIAutomationElement) -> Option<ActionOutcome> {
    unsafe {
        if let Ok(p) = e.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId) {
            let before = p.CurrentToggleState().ok();
            if p.Toggle().is_ok() {
                let after = p.CurrentToggleState().ok();
                if before.is_some() && after.is_some() && before != after {
                    return Some(ActionOutcome::confirmed(
                        "Toggled control via UIA TogglePattern.",
                        DeliveryUsed::BackgroundUia,
                        "toggle_state_changed",
                        format!("toggle state {:?} -> {:?}", before, after),
                    ));
                }
                return Some(ActionOutcome::unverifiable(
                    "Sent UIA TogglePattern toggle.",
                    DeliveryUsed::BackgroundUia,
                ));
            }
        }
        if let Ok(p) =
            e.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
        {
            let before = p.CurrentIsSelected().ok().map(|b| b.as_bool());
            if p.Select().is_ok() {
                let after = p.CurrentIsSelected().ok().map(|b| b.as_bool());
                if before != after && after == Some(true) {
                    return Some(ActionOutcome::confirmed(
                        "Selected item via UIA SelectionItemPattern.",
                        DeliveryUsed::BackgroundUia,
                        "selection_changed",
                        "IsSelected changed to true",
                    ));
                }
                return Some(ActionOutcome::unverifiable(
                    "Sent UIA SelectionItemPattern select.",
                    DeliveryUsed::BackgroundUia,
                ));
            }
        }
        if let Ok(p) =
            e.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
        {
            let _ = c.checkpoint();
            if p.Invoke().is_ok() {
                return Some(ActionOutcome::unverifiable(
                    "Performed UIA Invoke in background.",
                    DeliveryUsed::BackgroundUia,
                ));
            }
        }
        if let Ok(p) = e.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
            UIA_ExpandCollapsePatternId,
        ) {
            let before = p.CurrentExpandCollapseState().ok();
            let res = if before == Some(ExpandCollapseState_Expanded) {
                p.Collapse()
            } else {
                p.Expand()
            };
            if res.is_ok() {
                let after = p.CurrentExpandCollapseState().ok();
                if before.is_some() && after.is_some() && before != after {
                    return Some(ActionOutcome::confirmed(
                        "Toggled expand/collapse via UIA ExpandCollapsePattern.",
                        DeliveryUsed::BackgroundUia,
                        "expand_state_changed",
                        format!("{:?} -> {:?}", before, after),
                    ));
                }
                return Some(ActionOutcome::unverifiable(
                    "Sent UIA ExpandCollapsePattern action.",
                    DeliveryUsed::BackgroundUia,
                ));
            }
        }
        None
    }
}

pub fn try_bg_click(
    c: &Coordinator,
    uia: Option<&IUIAutomation>,
    target_hwnd: HWND,
    retained: Option<&IUIAutomationElement>,
    point: [i32; 2],
    button: &str,
    clicks: i64,
) -> BgAttempt {
    if is_elevation_blocked(target_hwnd) {
        return BgAttempt::Unavailable {
            code: "elevation_blocked",
            reason: "target window runs elevated (UIPI blocked)".into(),
        };
    }
    let probe = WindowProbe::capture(target_hwnd, Some(point));
    if button == "left" && clicks == 1 {
        let owned = if retained.is_none() {
            uia_element_in_window(uia, target_hwnd, point)
        } else {
            None
        };
        if let Some(el) = retained.or(owned.as_ref()) {
            if let Some(mut outcome) = try_uia_click(c, el) {
                if outcome.effect == super::cua_compat::Effect::Unverifiable {
                    if let Some((kind, detail)) = probe.verify_changed(c, 150) {
                        outcome = ActionOutcome::confirmed(
                            outcome.summary,
                            DeliveryUsed::BackgroundUia,
                            kind,
                            detail,
                        );
                    }
                }
                return BgAttempt::Done(outcome);
            }
        }
    }
    if clicks < 0 {
        return BgAttempt::Unavailable {
            code: "background_unavailable",
            reason: "negative click count".into(),
        };
    }
    if clicks == 0 {
        return BgAttempt::Unavailable {
            code: "background_unavailable",
            reason: "hover requires foreground cursor move".into(),
        };
    }
    let child = child_hwnd_at(target_hwnd, point);
    let lp = match screen_to_client_lparam(child, point) {
        Ok(lp) => lp,
        Err(e) => {
            return BgAttempt::Unavailable {
                code: "background_unavailable",
                reason: e,
            };
        }
    };
    let (down_msg, up_msg, dbl_msg, wparam) = match button {
        "left" => (WM_LBUTTONDOWN, WM_LBUTTONUP, WM_LBUTTONDBLCLK, 1usize),
        "right" => (WM_RBUTTONDOWN, WM_RBUTTONUP, WM_RBUTTONDOWN, 2usize),
        "middle" => (WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MBUTTONDOWN, 0x10usize),
        _ => {
            return BgAttempt::Unavailable {
                code: "background_unavailable",
                reason: format!("unsupported mouse button {button}"),
            };
        }
    };
    for i in 0..clicks {
        if c.checkpoint().is_err() {
            return BgAttempt::Done(ActionOutcome::refused(
                "control_stopped",
                "CONTROL_STOPPED during background click",
                None,
            ));
        }
        let msg = if i == 1 && clicks == 2 {
            dbl_msg
        } else {
            down_msg
        };
        unsafe {
            let _ = PostMessageW(child, msg, wparam, lp);
            let _ = PostMessageW(child, up_msg, 0, lp);
        }
        if i + 1 < clicks && c.sleep(Duration::from_millis(40)).is_err() {
            return BgAttempt::Done(ActionOutcome::refused(
                "control_stopped",
                "CONTROL_STOPPED during multi-click",
                None,
            ));
        }
    }
    let summary = format!(
        "Posted {clicks}x {button} click to HWND {} at ({},{}).",
        child as usize, point[0], point[1]
    );
    if let Some((kind, detail)) = probe.verify_changed(c, 150) {
        BgAttempt::Done(ActionOutcome::confirmed(
            summary,
            DeliveryUsed::BackgroundHwnd,
            kind,
            detail,
        ))
    } else {
        BgAttempt::Done(ActionOutcome::unverifiable(
            summary,
            DeliveryUsed::BackgroundHwnd,
        ))
    }
}

pub fn try_bg_type(
    c: &Coordinator,
    uia: Option<&IUIAutomation>,
    target_hwnd: HWND,
    retained: Option<&IUIAutomationElement>,
    point: [i32; 2],
    text: &str,
    clear: bool,
    caret: &str,
    press_enter: bool,
) -> BgAttempt {
    if is_elevation_blocked(target_hwnd) {
        return BgAttempt::Unavailable {
            code: "elevation_blocked",
            reason: "target window runs elevated (UIPI blocked)".into(),
        };
    }
    let child = child_hwnd_at(target_hwnd, point);
    let root_cls = hwnd_class(target_hwnd);
    let child_cls = hwnd_class(child);
    if is_chromium_window_class(&root_cls) || is_chromium_window_class(&child_cls) {
        return BgAttempt::Unavailable {
            code: "background_unavailable",
            reason: "Chromium/Electron surface (Chrome_WidgetWin_1) drops background text input".into(),
        };
    }
    if caret != "idle" && !clear {
        return BgAttempt::Unavailable {
            code: "background_unavailable",
            reason: "non-idle caret positioning requires foreground input".into(),
        };
    }
    let owned = if retained.is_none() {
        uia_element_in_window(uia, target_hwnd, point)
    } else {
        None
    };
    if let Some(el) = retained.or(owned.as_ref()) {
        unsafe {
            let is_pwd = el.CurrentIsPassword().is_ok_and(|b| b.as_bool());
            if let Ok(pattern) = el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            {
                if pattern.CurrentIsReadOnly().is_ok_and(|b| !b.as_bool()) {
                    let target_text = if clear {
                        text.to_owned()
                    } else {
                        let cur = read_element_value(el).unwrap_or_default();
                        format!("{cur}{text}")
                    };
                    if c.checkpoint().is_err() {
                        return BgAttempt::Done(ActionOutcome::refused(
                            "control_stopped",
                            "CONTROL_STOPPED before background SetValue",
                            None,
                        ));
                    }
                    if pattern.SetValue(&BSTR::from(target_text.as_str())).is_ok() {
                        if press_enter {
                            let h = uia_hwnd(el).unwrap_or(child);
                            let _ = PostMessageW(h, WM_KEYDOWN, 0x0D, 0);
                            let _ = PostMessageW(h, WM_KEYUP, 0x0D, 0);
                        }
                        if !is_pwd {
                            let deadline = Instant::now() + Duration::from_millis(150);
                            loop {
                                if let Some(actual) = read_element_value(el) {
                                    if actual == target_text
                                        || (!clear && actual.ends_with(text))
                                    {
                                        let shown = actual.chars().take(120).collect::<String>();
                                        return BgAttempt::Done(ActionOutcome::confirmed(
                                            format!("Set value via UIA ValuePattern; reads back '{shown}'."),
                                            DeliveryUsed::BackgroundUia,
                                            "value_readback",
                                            format!("reads back '{shown}'"),
                                        ));
                                    }
                                }
                                if Instant::now() >= deadline
                                    || c.sleep(Duration::from_millis(25)).is_err()
                                {
                                    break;
                                }
                            }
                        }
                        return BgAttempt::Done(ActionOutcome::unverifiable(
                            "Sent text via UIA ValuePattern (readback did not match immediately).",
                            DeliveryUsed::BackgroundUia,
                        ));
                    }
                }
            }
        }
    }
    // Classic Win32 Edit control path via EM_REPLACESEL / WM_CHAR.
    let lower_cls = child_cls.to_lowercase();
    if lower_cls.contains("edit") {
        unsafe {
            if clear {
                let mut r = 0usize;
                let _ = SendMessageTimeoutW(child, EM_SETSEL, 0, -1isize, SMTO_ABORTIFHUNG, 500, &mut r);
            }
            let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
            let mut r = 0usize;
            if SendMessageTimeoutW(
                child,
                EM_REPLACESEL,
                1,
                wide.as_ptr() as isize,
                SMTO_ABORTIFHUNG,
                500,
                &mut r,
            ) != 0
            {
                if press_enter {
                    let _ = PostMessageW(child, WM_KEYDOWN, 0x0D, 0);
                    let _ = PostMessageW(child, WM_KEYUP, 0x0D, 0);
                }
                if let Some(actual) = read_win32_text(child) {
                    if (clear && actual == text) || (!clear && actual.contains(text)) {
                        let shown = actual.chars().take(120).collect::<String>();
                        return BgAttempt::Done(ActionOutcome::confirmed(
                            format!("Set edit control text via EM_REPLACESEL; reads back '{shown}'."),
                            DeliveryUsed::BackgroundHwnd,
                            "value_readback",
                            format!("reads back '{shown}'"),
                        ));
                    }
                }
                return BgAttempt::Done(ActionOutcome::unverifiable(
                    "Sent text via EM_REPLACESEL.",
                    DeliveryUsed::BackgroundHwnd,
                ));
            }
        }
    }
    // Generic PostMessage WM_CHAR fallback is unreliable for modern apps; escalate instead.
    BgAttempt::Unavailable {
        code: "background_unavailable",
        reason: format!("window class '{child_cls}' has no writable UIA ValuePattern or classic Edit handle"),
    }
}

pub fn try_bg_scroll(
    c: &Coordinator,
    uia: Option<&IUIAutomation>,
    target_hwnd: HWND,
    retained: Option<&IUIAutomationElement>,
    point: Option<[i32; 2]>,
    horizontal: bool,
    direction: &str,
    wheel_times: i64,
) -> BgAttempt {
    if is_elevation_blocked(target_hwnd) {
        return BgAttempt::Unavailable {
            code: "elevation_blocked",
            reason: "target window runs elevated (UIPI blocked)".into(),
        };
    }
    if wheel_times < 0 {
        return BgAttempt::Unavailable {
            code: "background_unavailable",
            reason: "wheel_times must be nonnegative".into(),
        };
    }
    let sign = match (horizontal, direction) {
        (false, "up") | (true, "right") => 1i32,
        (false, "down") | (true, "left") => -1i32,
        _ => {
            return BgAttempt::Unavailable {
                code: "background_unavailable",
                reason: "direction does not match scroll type".into(),
            };
        }
    };
    let owned = if retained.is_none() {
        point.and_then(|p| uia_element_in_window(uia, target_hwnd, p))
    } else {
        None
    };
    if let Some(el) = retained.or(owned.as_ref()) {
        unsafe {
            if let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId) {
                let before = if horizontal {
                    p.CurrentHorizontalScrollPercent().ok()
                } else {
                    p.CurrentVerticalScrollPercent().ok()
                };
                let (ha, va) = match (horizontal, direction) {
                    (false, "up") => (ScrollAmount_NoAmount, ScrollAmount_SmallDecrement),
                    (false, "down") => (ScrollAmount_NoAmount, ScrollAmount_SmallIncrement),
                    (true, "left") => (ScrollAmount_SmallDecrement, ScrollAmount_NoAmount),
                    _ => (ScrollAmount_SmallIncrement, ScrollAmount_NoAmount),
                };
                let mut ok = true;
                for _ in 0..wheel_times.max(1) {
                    if c.checkpoint().is_err() {
                        return BgAttempt::Done(ActionOutcome::refused(
                            "control_stopped",
                            "CONTROL_STOPPED during UIA Scroll",
                            None,
                        ));
                    }
                    if p.Scroll(ha, va).is_err() {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    let after = if horizontal {
                        p.CurrentHorizontalScrollPercent().ok()
                    } else {
                        p.CurrentVerticalScrollPercent().ok()
                    };
                    if let (Some(b), Some(a)) = (before, after) {
                        if (a - b).abs() > 0.01 {
                            return BgAttempt::Done(ActionOutcome::confirmed(
                                format!("Scrolled {direction} via UIA ScrollPattern ({b:.1}% -> {a:.1}%)."),
                                DeliveryUsed::BackgroundUia,
                                "value_readback",
                                format!("scroll percent {b:.1}% -> {a:.1}%"),
                            ));
                        }
                    }
                    return BgAttempt::Done(ActionOutcome::unverifiable(
                        format!("Sent UIA ScrollPattern {direction}."),
                        DeliveryUsed::BackgroundUia,
                    ));
                }
            }
        }
    }
    let child = point.map(|p| child_hwnd_at(target_hwnd, p)).unwrap_or(target_hwnd);
    let root_cls = hwnd_class(target_hwnd);
    let child_cls = hwnd_class(child);
    if is_winforms_class(&root_cls) || is_winforms_class(&child_cls) {
        return BgAttempt::Unavailable {
            code: "background_unavailable",
            reason: format!("WinForms surface ({root_cls}) drops background mouse_scroll messages"),
        };
    }
    let p = point.unwrap_or_else(|| {
        hwnd_rect(target_hwnd)
            .map(|r| [(r[0] + r[2]) / 2, (r[1] + r[3]) / 2])
            .unwrap_or([0, 0])
    });
    let lp = match pack_lparam_xy(p[0], p[1]) {
        Ok(v) => v as usize as isize,
        Err(e) => {
            return BgAttempt::Unavailable {
                code: "background_unavailable",
                reason: e,
            };
        }
    };
    let probe = WindowProbe::capture(target_hwnd, Some(p));
    let msg = if horizontal {
        WM_MOUSEHWHEEL
    } else {
        WM_MOUSEWHEEL
    };
    let delta = ((sign * 120) as i16 as u16 as usize) << 16;
    for _ in 0..wheel_times {
        if c.checkpoint().is_err() {
            return BgAttempt::Done(ActionOutcome::refused(
                "control_stopped",
                "CONTROL_STOPPED during background scroll",
                None,
            ));
        }
        unsafe {
            let _ = PostMessageW(child, msg, delta, lp);
        }
    }
    let summary = format!(
        "Posted {wheel_times} {direction} wheel event(s) to HWND {} at ({},{}).",
        child as usize, p[0], p[1]
    );
    if let Some((kind, detail)) = probe.verify_changed(c, 150) {
        BgAttempt::Done(ActionOutcome::confirmed(
            summary,
            DeliveryUsed::BackgroundHwnd,
            kind,
            detail,
        ))
    } else {
        BgAttempt::Done(ActionOutcome::unverifiable(
            summary,
            DeliveryUsed::BackgroundHwnd,
        ))
    }
}

pub fn try_bg_shortcut(c: &Coordinator, target_hwnd: HWND, shortcut_str: &str) -> BgAttempt {
    if is_elevation_blocked(target_hwnd) {
        return BgAttempt::Unavailable {
            code: "elevation_blocked",
            reason: "target window runs elevated (UIPI blocked)".into(),
        };
    }
    let keys = match logic::shortcut(shortcut_str) {
        Ok(k) => k,
        Err(e) => {
            return BgAttempt::Done(ActionOutcome::refused("invalid_shortcut", e, None));
        }
    };
    if keys.len() != 1 || matches!(keys[0], 0x10 | 0x11 | 0x12 | 0x5b) {
        return BgAttempt::Unavailable {
            code: "background_unavailable",
            reason: "modifier chords do not update GetKeyState via PostMessage; use foreground delivery".into(),
        };
    }
    let cls = hwnd_class(target_hwnd);
    if is_chromium_window_class(&cls) {
        return BgAttempt::Unavailable {
            code: "background_unavailable",
            reason: "Chromium window drops background keyboard events".into(),
        };
    }
    if c.checkpoint().is_err() {
        return BgAttempt::Done(ActionOutcome::refused(
            "control_stopped",
            "CONTROL_STOPPED before background key",
            None,
        ));
    }
    let probe = WindowProbe::capture(target_hwnd, None);
    unsafe {
        let _ = PostMessageW(target_hwnd, WM_KEYDOWN, keys[0] as usize, 0);
        let _ = PostMessageW(target_hwnd, WM_KEYUP, keys[0] as usize, 0);
    }
    if let Some((kind, detail)) = probe.verify_changed(c, 150) {
        BgAttempt::Done(ActionOutcome::confirmed(
            format!("Posted key '{shortcut_str}' to HWND {}.", target_hwnd as usize),
            DeliveryUsed::BackgroundHwnd,
            kind,
            detail,
        ))
    } else {
        BgAttempt::Done(ActionOutcome::unverifiable(
            format!("Posted key '{shortcut_str}' to HWND {}.", target_hwnd as usize),
            DeliveryUsed::BackgroundHwnd,
        ))
    }
}

fn norm_menu_name(s: &str) -> String {
    s.replace('&', "")
        .split('(')
        .next()
        .unwrap_or(s)
        .trim()
        .to_lowercase()
}

fn find_menu_child(
    uia: &IUIAutomation,
    root: &IUIAutomationElement,
    segment: &str,
) -> Option<IUIAutomationElement> {
    let want = norm_menu_name(segment);
    let want_raw = segment.replace('&', "").trim().to_lowercase();
    unsafe {
        let cond = uia.CreateTrueCondition().ok()?;
        let items = root.FindAll(TreeScope_Descendants, &cond).ok()?;
        let count = items.Length().ok()?;
        let mut fallback = None;
        for i in 0..count.min(400) {
            let Ok(el) = items.GetElement(i) else {
                continue;
            };
            let ct = el.CurrentControlType().ok().map(|v| v.0).unwrap_or(0);
            if !matches!(ct, 50011 | 50000 | 50009 | 50010 | 50029 | 50037) {
                continue;
            }
            let name = el.CurrentName().ok().map(|s| s.to_string()).unwrap_or_default();
            let raw = name.replace('&', "").trim().to_lowercase();
            let norm = norm_menu_name(&name);
            if ct == 50011 && (raw == want_raw || norm == want) {
                return Some(el);
            }
            if fallback.is_none() && (raw == want_raw || norm == want) {
                fallback = Some(el);
            }
        }
        fallback
    }
}

fn find_same_pid_popup(uia: &IUIAutomation, pid: u32, segment: &str) -> Option<IUIAutomationElement> {
    let mut popups = Vec::new();
    unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let (pid, out) = &mut *(lparam as *mut (u32, Vec<HWND>));
        if IsWindowVisible(hwnd) != 0 && hwnd_pid(hwnd) == *pid {
            let cls = hwnd_class(hwnd);
            if cls == "#32768" || cls.contains("Popup") || cls.contains("Flyout") || cls == "DropDown" {
                out.push(hwnd);
            }
        }
        1
    }
    let mut ctx = (pid, popups);
    unsafe {
        EnumWindows(Some(collect), &mut ctx as *mut _ as isize);
    }
    popups = ctx.1;
    for h in popups {
        if let Ok(root) = unsafe { uia.ElementFromHandle(ComHwnd(h)) } {
            if let Some(el) = find_menu_child(uia, &root, segment) {
                return Some(el);
            }
        }
    }
    None
}

fn collapse_all(opened: &[IUIAutomationExpandCollapsePattern]) {
    for p in opened.iter().rev() {
        unsafe {
            let _ = p.Collapse();
        }
    }
}

/// UIA MenuItem background-first traversal supporting classic `#32768` popups
/// and WinUI 3 / XAML `PopupHost` flyouts. Falls back to foreground only when
/// `delivery_mode` is `Auto` or `Foreground`.
pub fn invoke_menu(
    c: &Coordinator,
    uia: Option<&IUIAutomation>,
    input: &Input,
    owner: &str,
    target_hwnd: HWND,
    path: &[String],
    mode: DeliveryMode,
) -> Result<ActionOutcome, String> {
    if path.is_empty() || path.len() > MENU_MAX_DEPTH {
        return Err(format!("path must contain 1..={MENU_MAX_DEPTH} segments"));
    }
    if path.iter().any(|s| s.trim().is_empty()) {
        return Err("menu path segments must be non-empty".into());
    }
    if is_elevation_blocked(target_hwnd) {
        return Ok(ActionOutcome::refused(
            "elevation_blocked",
            "target window runs elevated (UIPI blocked)",
            None,
        ));
    }
    let Some(uia) = uia else {
        return Ok(ActionOutcome::refused(
            "background_unavailable",
            "UI Automation is unavailable",
            Some(json!({"recommended": "foreground", "reason": "UIA unavailable"})),
        ));
    };
    let pid = hwnd_pid(target_hwnd);
    let probe = WindowProbe::capture(target_hwnd, None);
    let mut opened: Vec<IUIAutomationExpandCollapsePattern> = Vec::new();
    let mut fallback_reason: Option<String> = None;

    if mode != DeliveryMode::Foreground {
        let root_el = unsafe { uia.ElementFromHandle(ComHwnd(target_hwnd)) }.ok();
        let mut cur_scope = root_el.clone();
        let mut bg_ok = root_el.is_some();
        for (idx, seg) in path.iter().enumerate() {
            if c.checkpoint().is_err() {
                collapse_all(&opened);
                return Ok(ActionOutcome::refused(
                    "control_stopped",
                    "CONTROL_STOPPED during menu traversal",
                    None,
                ));
            }
            let found = if idx == 0 {
                cur_scope.as_ref().and_then(|r| find_menu_child(uia, r, seg))
            } else {
                // Poll <= 300ms for popup menu (#32768 or WinUI 3/XAML PopupHost).
                let deadline = Instant::now() + Duration::from_millis(300);
                let mut hit = None;
                loop {
                    if let Some(el) = find_same_pid_popup(uia, pid, seg) {
                        hit = Some(el);
                        break;
                    }
                    if let Some(r) = root_el.as_ref().or(cur_scope.as_ref()) {
                        if let Some(el) = find_menu_child(uia, r, seg) {
                            hit = Some(el);
                            break;
                        }
                    }
                    if Instant::now() >= deadline {
                        break;
                    }
                    if c.sleep(Duration::from_millis(25)).is_err() {
                        collapse_all(&opened);
                        return Ok(ActionOutcome::refused(
                            "control_stopped",
                            "CONTROL_STOPPED while waiting for submenu",
                            None,
                        ));
                    }
                }
                hit
            };
            let Some(el) = found else {
                fallback_reason = Some(format!("menu segment {idx} ('{seg}') not found via background UIA"));
                bg_ok = false;
                break;
            };
            if idx + 1 < path.len() {
                let expanded = unsafe {
                    if let Ok(ec) =
                        el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                            UIA_ExpandCollapsePatternId,
                        )
                    {
                        if ec.Expand().is_ok() {
                            opened.push(ec);
                            true
                        } else {
                            false
                        }
                    } else if let Ok(inv) =
                        el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                    {
                        inv.Invoke().is_ok()
                    } else {
                        false
                    }
                };
                if !expanded {
                    fallback_reason = Some(format!("menu segment {idx} ('{seg}') lacks background Expand/Invoke pattern"));
                    bg_ok = false;
                    break;
                }
                cur_scope = Some(el);
            } else {
                let invoked = unsafe {
                    if let Ok(inv) =
                        el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                    {
                        inv.Invoke().is_ok()
                    } else if let Ok(tg) =
                        el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                    {
                        tg.Toggle().is_ok()
                    } else if let Ok(sel) =
                        el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                            UIA_SelectionItemPatternId,
                        )
                    {
                        sel.Select().is_ok()
                    } else {
                        false
                    }
                };
                if !invoked {
                    fallback_reason = Some(format!("menu leaf '{seg}' lacks background Invoke/Toggle/Select pattern"));
                    bg_ok = false;
                }
            }
        }
        if bg_ok {
            let summary = format!("Invoked menu path {:?} via background UIA.", path);
            if let Some((kind, detail)) = probe.verify_changed(c, 150) {
                return Ok(ActionOutcome::confirmed(
                    summary,
                    DeliveryUsed::BackgroundUia,
                    kind,
                    detail,
                ));
            }
            return Ok(ActionOutcome::unverifiable(
                summary,
                DeliveryUsed::BackgroundUia,
            ));
        }
        collapse_all(&opened);
        if mode == DeliveryMode::Background {
            let reason = fallback_reason.unwrap_or_else(|| "menu path unavailable in background".into());
            return Ok(ActionOutcome::refused(
                "background_unavailable",
                reason.clone(),
                Some(json!({"recommended": "foreground", "reason": reason})),
            ));
        }
    }

    // Controlled foreground escalation with verified focus and best-effort restore.
    c.begin(owner)?;
    let prev_fg = unsafe { GetForegroundWindow() };
    if !foreground_matches(target_hwnd, prev_fg) {
        if let Err(e) = focus_verified(Some(c), target_hwnd) {
            let code = super::cua_compat::classify_focus_error(&e);
            return Ok(ActionOutcome::refused(
                code,
                format!(
                    "Refused foreground menu clicks because target window did not gain focus: {e}"
                ),
                None,
            ));
        }
    }
    let _ = c.sleep(Duration::from_millis(80));
    let root_el = unsafe { uia.ElementFromHandle(ComHwnd(target_hwnd)) }
        .map_err(|e| format!("UIA ElementFromHandle failed: {e}"))?;
    let mut step_err: Option<String> = None;
    for (idx, seg) in path.iter().enumerate() {
        let el = if idx == 0 {
            find_menu_child(uia, &root_el, seg)
        } else {
            let deadline = Instant::now() + Duration::from_millis(300);
            let mut hit = None;
            loop {
                if let Some(found) = find_same_pid_popup(uia, pid, seg)
                    .or_else(|| find_menu_child(uia, &root_el, seg))
                {
                    hit = Some(found);
                    break;
                }
                if Instant::now() >= deadline {
                    break;
                }
                c.sleep(Duration::from_millis(25))?;
            }
            hit
        };
        let Some(el) = el else {
            step_err = Some(format!("Menu segment {idx} ('{seg}') not found"));
            break;
        };
        let rect = unsafe { el.CurrentBoundingRectangle() }
            .map_err(|e| format!("menu bounds unavailable: {e}"))?;
        let center = [(rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2];
        input.click(center, "left", 1)?;
        let _ = c.sleep(Duration::from_millis(80));
    }
    let restored = if mode == DeliveryMode::Auto {
        Some(restore_foreground_best_effort(c, prev_fg, target_hwnd))
    } else {
        None
    };
    if let Some(err) = step_err {
        return Ok(ActionOutcome::refused("menu_path_unavailable", err, None)
            .with_focus_restored(restored));
    }
    let summary = format!("Invoked menu path {:?} via foreground clicks.", path);
    let outcome = if let Some((kind, detail)) = probe.verify_changed(c, 150) {
        ActionOutcome::confirmed(summary, DeliveryUsed::Foreground, kind, detail)
    } else {
        ActionOutcome::unverifiable(summary, DeliveryUsed::Foreground)
    };
    Ok(outcome.with_focus_restored(restored))
}
