// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.
// Adapted for Maxa Device from trycua/cua libs/cua-driver
// rust/crates/platform-windows/src/dpi.rs @ ad1db71136ee4dcdf7e3e1b9b1ba4393582befe5.

use windows_sys::Win32::{
    Foundation::HWND,
    Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONEAREST},
    UI::HiDpi::{
        AreDpiAwarenessContextsEqual, GetDpiForMonitor, GetDpiForWindow,
        GetThreadDpiAwarenessContext, SetThreadDpiAwarenessContext,
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI,
    },
};

/// Ensure the current thread runs in `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2`.
pub fn use_per_monitor_v2_for_current_thread() -> Result<(), String> {
    let previous =
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    if previous.is_null() {
        return Err(format!(
            "SetThreadDpiAwarenessContext(PER_MONITOR_AWARE_V2) failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    if !current_thread_uses_per_monitor_v2() {
        return Err("thread did not enter PER_MONITOR_AWARE_V2 DPI context".into());
    }
    Ok(())
}

pub fn current_thread_uses_per_monitor_v2() -> bool {
    unsafe {
        AreDpiAwarenessContextsEqual(
            GetThreadDpiAwarenessContext(),
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        ) != 0
    }
}

/// Return effective `(dpi_x, dpi_y)` for the monitor nearest `hwnd`.
pub fn monitor_dpi_for_hwnd(hwnd: HWND) -> Option<(u32, u32)> {
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if monitor.is_null() {
            return None;
        }
        let (mut dx, mut dy) = (0u32, 0u32);
        if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) == 0 && dx > 0 && dy > 0 {
            Some((dx, dy))
        } else {
            None
        }
    }
}

/// Return logical DPI for `hwnd` (or 0 if unavailable).
pub fn window_dpi(hwnd: HWND) -> u32 {
    unsafe { GetDpiForWindow(hwnd) }
}
