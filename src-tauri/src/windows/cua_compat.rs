// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.
// Adapted for Maxa Device (Apache-2.0 host integration) from trycua/cua
// libs/cua-driver @ ad1db71136ee4dcdf7e3e1b9b1ba4393582befe5 (0.87.0).
// Pure platform-independent helpers: unit-tested on Linux and Windows.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Maximum uncompressed 32-bpp BGRA capture buffer size (1 GiB).
pub const MAX_CAPTURE_BYTES: u32 = 1 << 30;
const _: () = assert!((MAX_CAPTURE_BYTES as u64) <= (isize::MAX as u64));

pub const REDACTED: &str = "[redacted]";
pub const BATCH_MAX_STEPS: usize = 64;
pub const BATCH_MAX_DELAY_MS: u64 = 2000;
pub const BATCH_DEFAULT_DELAY_MS: u64 = 50;
pub const BATCH_TIMEOUT_SECS: u64 = 60;
pub const BATCH_ERROR_TEXT_BUDGET: usize = 4096;
pub const BATCH_ALLOWED_TOOLS: &[&str] = &["Click", "Type", "Scroll", "Move", "Shortcut"];

pub const RECORDING_MAX_SECS: u64 = 600;
pub const RECORDING_MAX_STEPS: usize = 500;
pub const RECORDING_MAX_BYTES: u64 = 512 * 1024 * 1024;
pub const RECORDING_MAX_REDACTIONS: usize = 64;
pub const CLIPBOARD_MAX_FILES: usize = 256;
pub const MENU_MAX_DEPTH: usize = 8;

/// Strip Windows verbatim extended-length prefixes (`\\?\UNC\...` -> `\\...`,
/// `\\?\C:\...` -> `C:\...`) so Shell/WinForms `CF_HDROP` consumers and
/// returned paths behave normally.
pub fn strip_verbatim_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\unc\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        path.to_owned()
    }
}

/// Pure BGRA byte-length guard rejecting non-positive inputs, overflow, or >1 GiB.
pub fn checked_bgra_byte_len(w: i32, h: i32) -> Option<u32> {
    let w = u32::try_from(w).ok().filter(|&v| v > 0)?;
    let h = u32::try_from(h).ok().filter(|&v| v > 0)?;
    let bytes = w.checked_mul(h)?.checked_mul(4)?;
    (bytes <= MAX_CAPTURE_BYTES).then_some(bytes)
}

/// Convert physical `(w, h)` pixels on `monitor_dpi` into logical dimensions
/// `PrintWindow` renders for a DPI-virtualized window at `window_dpi`.
pub fn scale_logical_dims(
    w: i32,
    h: i32,
    window_dpi: u32,
    monitor_dpi: (u32, u32),
) -> Option<(i32, i32)> {
    let (mon_x, mon_y) = monitor_dpi;
    if w <= 0
        || h <= 0
        || window_dpi == 0
        || mon_x == 0
        || mon_y == 0
        || (window_dpi == mon_x && window_dpi == mon_y)
    {
        return None;
    }
    let scale = |v: i32, den: u32| -> Option<i32> {
        let num = u64::from(v as u32)
            .checked_mul(u64::from(window_dpi))?
            .checked_add(u64::from(den) / 2)?;
        i32::try_from((num / u64::from(den)).max(1)).ok()
    };
    let (lw, lh) = (scale(w, mon_x)?, scale(h, mon_y)?);
    checked_bgra_byte_len(lw, lh)?;
    (lw != w || lh != h).then_some((lw, lh))
}

/// Pack `(x, y)` window-local client coordinates into a Win32 `LPARAM`.
pub fn pack_lparam_xy(x: i32, y: i32) -> Result<u32, String> {
    if !(i16::MIN as i32..=i16::MAX as i32).contains(&x) {
        return Err(format!("LPARAM pack: x={x} outside i16 range"));
    }
    if !(i16::MIN as i32..=i16::MAX as i32).contains(&y) {
        return Err(format!("LPARAM pack: y={y} outside i16 range"));
    }
    Ok(((y as u16 as u32) << 16) | (x as u16 as u32))
}

/// True when `class_name` identifies a Chromium, Electron, CEF, or WebView2 surface.
pub fn is_chromium_window_class(class_name: &str) -> bool {
    class_name.starts_with("Chrome_WidgetWin_")
        || class_name.starts_with("CefBrowser")
        || class_name == "Chrome_RenderWidgetHostHWND"
}

/// True when `class_name` belongs to WinForms (whose scroll wheel ignores PostMessage).
pub fn is_winforms_class(class_name: &str) -> bool {
    class_name.starts_with("WindowsForms10.")
}

/// Remembers windows whose `PrintWindow` bitmap returned black (TTL 30s, cap 32).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowIdentity {
    pub hwnd: u64,
    pub pid: u32,
    pub process_started: u64,
}

struct BlackHint {
    window: WindowIdentity,
    size: (i32, i32),
    proven: Instant,
}

pub struct BlackPrintWindows(VecDeque<BlackHint>);

impl Default for BlackPrintWindows {
    fn default() -> Self {
        Self::new()
    }
}

impl BlackPrintWindows {
    pub const TTL: Duration = Duration::from_secs(30);
    pub const CAPACITY: usize = 32;

    pub const fn new() -> Self {
        Self(VecDeque::new())
    }

    pub fn contains(&mut self, window: WindowIdentity, size: (i32, i32), now: Instant) -> bool {
        self.0.retain(|hint| {
            now.saturating_duration_since(hint.proven) < Self::TTL
                && (hint.window.hwnd != window.hwnd || (hint.window, hint.size) == (window, size))
        });
        self.0.iter().any(|hint| hint.window == window)
    }

    pub fn insert(&mut self, window: WindowIdentity, size: (i32, i32), now: Instant) {
        self.forget(window.hwnd);
        if self.0.len() == Self::CAPACITY {
            self.0.pop_front();
        }
        self.0.push_back(BlackHint {
            window,
            size,
            proven: now,
        });
    }

    pub fn forget(&mut self, hwnd: u64) {
        self.0.retain(|hint| hint.window.hwnd != hwnd);
    }
}

/// Parse optional `coordinate_space: {width, height}` (strict positive integers).
pub fn parse_coordinate_space(v: &Value) -> Result<Option<[u32; 2]>, String> {
    if v.is_null() {
        return Ok(None);
    }
    let obj = v
        .as_object()
        .ok_or("coordinate_space must be an object with width and height")?;
    let w = obj
        .get("width")
        .and_then(|x| x.as_u64())
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&n| n > 0)
        .ok_or("coordinate_space.width must be a positive integer")?;
    let h = obj
        .get("height")
        .and_then(|x| x.as_u64())
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&n| n > 0)
        .ok_or("coordinate_space.height must be a positive integer")?;
    Ok(Some([w, h]))
}

/// Map a point from caller-supplied `coordinate_space` (rescaled screenshot)
/// into the delivered screenshot space, then into physical desktop/window pixels.
pub fn map_coordinate_space_to_physical(
    pt: [i32; 2],
    space: [u32; 2],
    delivered: [u32; 2],
    capture_rect: [i32; 4],
) -> Result<[i32; 2], String> {
    if space[0] == 0 || space[1] == 0 || delivered[0] == 0 || delivered[1] == 0 {
        return Err("coordinate_space and delivered dimensions must be positive".into());
    }
    let orig_w = capture_rect[2] - capture_rect[0];
    let orig_h = capture_rect[3] - capture_rect[1];
    if orig_w <= 0 || orig_h <= 0 {
        return Err("capture rect must have positive extent".into());
    }
    // Step 1: caller coordinate_space -> delivered image space (independent axes)
    let img_x = pt[0] as f64 * delivered[0] as f64 / space[0] as f64;
    let img_y = pt[1] as f64 * delivered[1] as f64 / space[1] as f64;
    // Step 2: delivered image space -> physical rect with origin (supports negative origins)
    let phys_x = capture_rect[0] + (img_x * orig_w as f64 / delivered[0] as f64).round() as i32;
    let phys_y = capture_rect[1] + (img_y * orig_h as f64 / delivered[1] as f64).round() as i32;
    Ok([phys_x, phys_y])
}

/// In-memory-only secret redaction for trajectory recording text artifacts.
#[derive(Clone, Default)]
pub struct Redactions(Arc<Vec<String>>);

impl Redactions {
    pub fn new(values: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut values: Vec<String> = values.into_iter().collect();
        if values.len() > RECORDING_MAX_REDACTIONS {
            return Err(format!(
                "redact_values accepts at most {RECORDING_MAX_REDACTIONS} entries"
            ));
        }
        if values.iter().any(|v| v.is_empty()) {
            return Err("redact_values entries must be non-empty".into());
        }
        values.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        values.dedup();
        Ok(Self(Arc::new(values)))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn scrub_str(&self, text: &str) -> Option<String> {
        let mut out: Option<String> = None;
        for value in self.0.iter() {
            let current = out.as_deref().unwrap_or(text);
            if current.contains(value.as_str()) {
                out = Some(current.replace(value.as_str(), REDACTED));
            }
        }
        out
    }

    pub fn scrub_json(&self, value: &mut Value) -> bool {
        if self.is_empty() {
            return false;
        }
        match value {
            Value::String(text) => match self.scrub_str(text) {
                Some(scrubbed) => {
                    *text = scrubbed;
                    true
                }
                None => false,
            },
            Value::Array(items) => items
                .iter_mut()
                .fold(false, |hit, item| self.scrub_json(item) | hit),
            Value::Object(map) => {
                let mut hit = false;
                let keys: Vec<String> = map.keys().cloned().collect();
                for key in keys {
                    let mut child = map.remove(&key).unwrap_or(Value::Null);
                    hit |= self.scrub_json(&mut child);
                    let key = match self.scrub_str(&key) {
                        Some(scrubbed) => {
                            hit = true;
                            scrubbed
                        }
                        None => key,
                    };
                    map.insert(key, child);
                }
                hit
            }
            _ => false,
        }
    }

    pub fn clear(&mut self) {
        self.0 = Arc::new(Vec::new());
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
    Auto,
    Background,
    Foreground,
}

impl DeliveryMode {
    pub fn parse(v: &Value, default: Self) -> Result<Self, String> {
        match v {
            Value::Null => Ok(default),
            Value::String(s) => match s.as_str() {
                "auto" => Ok(Self::Auto),
                "background" => Ok(Self::Background),
                "foreground" => Ok(Self::Foreground),
                _ => Err(format!(
                    "delivery_mode must be auto, background, or foreground (got {s})"
                )),
            },
            _ => Err("delivery_mode must be a string".into()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryUsed {
    BackgroundUia,
    BackgroundHwnd,
    Foreground,
    None,
}

impl DeliveryUsed {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BackgroundUia => "background_uia",
            Self::BackgroundHwnd => "background_hwnd",
            Self::Foreground => "foreground",
            Self::None => "none",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    Confirmed,
    Unverifiable,
    Refused,
}

impl Effect {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::Unverifiable => "unverifiable",
            Self::Refused => "refused",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ActionOutcome {
    pub summary: String,
    pub delivery_used: DeliveryUsed,
    pub effect: Effect,
    pub evidence: Vec<Value>,
    pub escalation: Option<Value>,
    pub focus_restored: Option<bool>,
    pub refusal_code: Option<&'static str>,
}

impl ActionOutcome {
    pub fn confirmed(summary: impl Into<String>, delivery: DeliveryUsed, kind: &str, detail: impl Into<String>) -> Self {
        Self {
            summary: summary.into(),
            delivery_used: delivery,
            effect: Effect::Confirmed,
            evidence: vec![json!({"kind": kind, "detail": detail.into()})],
            escalation: None,
            focus_restored: None,
            refusal_code: None,
        }
    }

    pub fn unverifiable(summary: impl Into<String>, delivery: DeliveryUsed) -> Self {
        Self {
            summary: summary.into(),
            delivery_used: delivery,
            effect: Effect::Unverifiable,
            evidence: vec![],
            escalation: None,
            focus_restored: None,
            refusal_code: None,
        }
    }

    pub fn refused(
        code: &'static str,
        summary: impl Into<String>,
        escalation: Option<Value>,
    ) -> Self {
        Self {
            summary: summary.into(),
            delivery_used: DeliveryUsed::None,
            effect: Effect::Refused,
            evidence: vec![json!({"kind": "refusal", "code": code})],
            escalation,
            focus_restored: None,
            refusal_code: Some(code),
        }
    }

    pub fn with_focus_restored(mut self, restored: Option<bool>) -> Self {
        self.focus_restored = restored;
        self
    }

    pub fn is_error(&self) -> bool {
        self.effect == Effect::Refused
    }

    pub fn to_meta(&self) -> Value {
        let mut meta = json!({
            "delivery_used": self.delivery_used.as_str(),
            "effect": self.effect.as_str(),
            "evidence": self.evidence,
        });
        if let Some(code) = self.refusal_code {
            meta["reason"] = json!(code);
        }
        if let Some(esc) = &self.escalation {
            meta["escalation"] = esc.clone();
        }
        if let Some(restored) = self.focus_restored {
            meta["focus_restored"] = json!(restored);
        }
        meta
    }

    /// Format MCP content text preserving human-readable summary plus machine metadata.
    pub fn format_text(&self) -> String {
        let meta = self.to_meta();
        format!("{}\n{}", self.summary, meta)
    }

    pub fn to_mcp_result(&self) -> Value {
        json!({
            "isError": self.is_error(),
            "content": [{"type": "text", "text": self.format_text()}],
        })
    }
}

/// Validate a `Clipboard(mode="set", files=[...])` list before touching the clipboard.
pub fn validate_file_list(v: &Value) -> Result<Vec<String>, String> {
    let arr = v
        .as_array()
        .ok_or("files must be an array of absolute paths")?;
    if arr.is_empty() || arr.len() > CLIPBOARD_MAX_FILES {
        return Err(format!(
            "files must contain between 1 and {CLIPBOARD_MAX_FILES} entries"
        ));
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or("files entries must be strings")?;
        if s.is_empty() || s.chars().any(|c| c.is_control()) {
            return Err("files entries must be non-empty and contain no control characters".into());
        }
        out.push(s.to_owned());
    }
    Ok(out)
}

/// Build UTF-16 `DROPFILES` binary payload for Windows `CF_HDROP` (`fWide = 1`).
pub fn encode_dropfiles(paths: &[String]) -> Vec<u8> {
    // DROPFILES is 20 bytes: pFiles(u32), pt.x(i32), pt.y(i32), fNC(u32), fWide(u32).
    let mut out = Vec::with_capacity(20 + 64);
    out.extend_from_slice(&20u32.to_le_bytes()); // pFiles offset
    out.extend_from_slice(&0i32.to_le_bytes()); // pt.x
    out.extend_from_slice(&0i32.to_le_bytes()); // pt.y
    out.extend_from_slice(&0u32.to_le_bytes()); // fNC
    out.extend_from_slice(&1u32.to_le_bytes()); // fWide = TRUE (UTF-16)
    for p in paths {
        let clean = strip_verbatim_prefix(p);
        for u in clean.encode_utf16() {
            out.extend_from_slice(&u.to_le_bytes());
        }
        out.extend_from_slice(&0u16.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes()); // double NUL terminator
    out
}

/// Validate a `Batch` invocation's top-level bounds & tool allowlist before running step 0.
pub fn validate_batch_header(a: &Value) -> Result<(Vec<Value>, u64, bool, bool), String> {
    let steps = a["steps"]
        .as_array()
        .ok_or("INVALID_BATCH: steps must be an array")?;
    if steps.is_empty() || steps.len() > BATCH_MAX_STEPS {
        return Err(format!(
            "INVALID_BATCH: steps length must be 1..={BATCH_MAX_STEPS}"
        ));
    }
    let delay_ms = match &a["delay_ms"] {
        Value::Null => BATCH_DEFAULT_DELAY_MS,
        v => v
            .as_u64()
            .filter(|&d| d <= BATCH_MAX_DELAY_MS)
            .ok_or_else(|| format!("INVALID_BATCH: delay_ms must be 0..={BATCH_MAX_DELAY_MS}"))?,
    };
    let stop_on_error = match &a["stop_on_error"] {
        Value::Null => true,
        Value::Bool(b) => *b,
        Value::String(s) if s.eq_ignore_ascii_case("true") => true,
        Value::String(s) if s.eq_ignore_ascii_case("false") => false,
        _ => return Err("INVALID_BATCH: stop_on_error must be boolean".into()),
    };
    let observe = match &a["observe"] {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) if s.eq_ignore_ascii_case("true") => true,
        Value::String(s) if s.eq_ignore_ascii_case("false") => false,
        _ => return Err("INVALID_BATCH: observe must be boolean".into()),
    };
    for (idx, step) in steps.iter().enumerate() {
        let obj = step
            .as_object()
            .ok_or_else(|| format!("INVALID_BATCH: step {idx} must be an object"))?;
        let tool = obj
            .get("tool")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("INVALID_BATCH: step {idx} missing tool"))?;
        if !BATCH_ALLOWED_TOOLS.contains(&tool) {
            return Err(format!(
                "INVALID_BATCH: step {idx} tool '{tool}' is not allowed in Batch (allowed: {})",
                BATCH_ALLOWED_TOOLS.join(", ")
            ));
        }
        if !obj.get("args").is_some_and(|v| v.is_object()) {
            return Err(format!("INVALID_BATCH: step {idx} args must be an object"));
        }
    }
    Ok((steps.clone(), delay_ms, stop_on_error, observe))
}

/// Detect whether an RGBA image buffer is completely black (RGB all 0).
pub fn is_all_black_rgba(rgba: &[u8]) -> bool {
    if rgba.is_empty() {
        return true;
    }
    // Sample up to ~4096 pixels for speed, confirming full buffer only if samples are black.
    let stride = (rgba.len() / 4 / 4096).max(1);
    for px in rgba.chunks_exact(4).step_by(stride) {
        if px[0] != 0 || px[1] != 0 || px[2] != 0 {
            return false;
        }
    }
    rgba.chunks_exact(4)
        .all(|px| px[0] == 0 && px[1] == 0 && px[2] == 0)
}

/// Compute simple fraction of pixels differing significantly between two equal-sized RGBA buffers.
pub fn diff_fraction_rgba(a: &[u8], b: &[u8]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let total = a.len() / 4;
    let changed = a
        .chunks_exact(4)
        .zip(b.chunks_exact(4))
        .filter(|(p, q)| {
            (p[0] as i16 - q[0] as i16).abs()
                + (p[1] as i16 - q[1] as i16).abs()
                + (p[2] as i16 - q[2] as i16).abs()
                >= 12
        })
        .count();
    changed as f64 / total as f64
}

/// Decide whether `fg_hwnd` satisfies foreground focus for `target_hwnd`
/// before dispatching foreground `SendInput`.
/// Matches exact HWND, root ancestor relationship, or same-PID shared root owner
/// (such as an owned modal dialog or popup belonging to the target window).
#[allow(clippy::too_many_arguments)]
pub fn foreground_matches_target(
    target_hwnd: usize,
    target_root: usize,
    target_root_owner: usize,
    target_pid: u32,
    fg_hwnd: usize,
    fg_root: usize,
    fg_root_owner: usize,
    fg_pid: u32,
) -> bool {
    if target_hwnd == 0 || fg_hwnd == 0 {
        return false;
    }
    if fg_hwnd == target_hwnd
        || fg_root == target_hwnd
        || (target_root != 0 && fg_hwnd == target_root)
    {
        return true;
    }
    target_pid != 0
        && fg_pid == target_pid
        && target_root_owner != 0
        && fg_root_owner == target_root_owner
}

/// Return true when foreground action dispatch must verify/acquire focus on `target_hwnd`.
pub fn should_enforce_foreground_focus(
    mode: DeliveryMode,
    has_explicit_hwnd: bool,
    has_target_hwnd: bool,
) -> bool {
    has_target_hwnd
        && (mode == DeliveryMode::Auto || (mode == DeliveryMode::Foreground && has_explicit_hwnd))
}

/// Classify an error returned by `focus_verified` into an `ActionOutcome` refusal code.
pub fn classify_focus_error(err: &str) -> &'static str {
    if err.contains("CONTROL_STOPPED") {
        "control_stopped"
    } else if err.starts_with("STALE_HWND") {
        "stale_hwnd"
    } else {
        "foreground_focus_denied"
    }
}

/// Bound an error string so optional post-batch observation cannot truncate it away.
pub fn bound_error_text(text: &str) -> String {
    if text.len() <= BATCH_ERROR_TEXT_BUDGET {
        return text.to_owned();
    }
    let mut end = BATCH_ERROR_TEXT_BUDGET;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_verbatim_handles_drive_and_unc_and_plain() {
        assert_eq!(
            strip_verbatim_prefix(r"\\?\C:\Users\zhaog\a.txt"),
            r"C:\Users\zhaog\a.txt"
        );
        assert_eq!(
            strip_verbatim_prefix(r"\\?\UNC\server\share\dir\f.png"),
            r"\\server\share\dir\f.png"
        );
        assert_eq!(
            strip_verbatim_prefix(r"\\?\unc\srv\sh\f.txt"),
            r"\\srv\sh\f.txt"
        );
        assert_eq!(
            strip_verbatim_prefix(r"C:\normal\path.txt"),
            r"C:\normal\path.txt"
        );
    }

    #[test]
    fn encode_dropfiles_strips_verbatim_and_double_nuls() {
        let buf = encode_dropfiles(&[
            r"\\?\C:\tmp\a.txt".into(),
            r"\\?\UNC\host\share\b.png".into(),
        ]);
        assert_eq!(u32::from_le_bytes(buf[0..4].try_into().unwrap()), 20);
        assert_eq!(u32::from_le_bytes(buf[16..20].try_into().unwrap()), 1);
        let units: Vec<u16> = buf[20..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let decoded = String::from_utf16(&units).unwrap();
        assert_eq!(decoded, "C:\\tmp\\a.txt\0\\\\host\\share\\b.png\0\0");
    }

    #[test]
    fn bgra_and_dpi_scaling_guards() {
        assert_eq!(checked_bgra_byte_len(1, 1), Some(4));
        assert_eq!(checked_bgra_byte_len(16_384, 16_384), Some(MAX_CAPTURE_BYTES));
        assert_eq!(checked_bgra_byte_len(16_385, 16_384), None);
        assert_eq!(checked_bgra_byte_len(0, 100), None);
        assert_eq!(checked_bgra_byte_len(-5, 100), None);
        assert_eq!(scale_logical_dims(1100, 575, 96, (120, 120)), Some((880, 460)));
        assert_eq!(scale_logical_dims(800, 600, 144, (96, 96)), Some((1200, 900)));
        assert_eq!(scale_logical_dims(1080, 564, 120, (120, 120)), None);
        assert_eq!(scale_logical_dims(20_000, 20_000, 144, (96, 96)), None);
    }

    #[test]
    fn lparam_round_trips_signed_coords_and_rejects_overflow() {
        for (x, y) in [(0, 0), (120, 45), (-1198, 292), (-1795, -383), (32767, -32768)] {
            let lp = pack_lparam_xy(x, y).unwrap();
            assert_eq!((lp & 0xFFFF) as i16 as i32, x);
            assert_eq!(((lp >> 16) & 0xFFFF) as i16 as i32, y);
        }
        assert!(pack_lparam_xy(32768, 0).is_err());
        assert!(pack_lparam_xy(0, -32769).is_err());
    }

    #[test]
    fn coordinate_space_maps_scaled_and_negative_origin_rects() {
        // 0.5x rescaled image over a secondary monitor at (-1920, -100, 0, 980).
        let pt = map_coordinate_space_to_physical([240, 135], [480, 270], [960, 540], [-1920, -100, 0, 980]).unwrap();
        assert_eq!(pt, [-960, 440]);
        // Window capture downscaled 504x451 -> 252x226, click (40,58) at origin (100,100).
        let pt2 = map_coordinate_space_to_physical([40, 58], [252, 226], [252, 226], [100, 100, 604, 551]).unwrap();
        assert_eq!(pt2, [180, 216]);
        assert!(parse_coordinate_space(&json!({"width": 0, "height": 100})).is_err());
        assert_eq!(parse_coordinate_space(&Value::Null).unwrap(), None);
    }

    #[test]
    fn black_print_window_hints_expire_and_check_identity() {
        let now = Instant::now();
        let w = WindowIdentity { hwnd: 1, pid: 7, process_started: 100 };
        let mut hints = BlackPrintWindows::new();
        hints.insert(w, (800, 600), now);
        assert!(hints.contains(w, (800, 600), now + Duration::from_secs(10)));
        assert!(!hints.contains(w, (800, 600), now + BlackPrintWindows::TTL));
        hints.insert(w, (800, 600), now);
        assert!(!hints.contains(WindowIdentity { pid: 8, ..w }, (800, 600), now));
    }

    #[test]
    fn redactions_scrub_nested_json_longest_first() {
        let r = Redactions::new(["sec".into(), "secret-token".into()]).unwrap();
        let mut v = json!({"k": "prefix secret-token suffix sec", "secret-token": [1, "secret-token"]});
        assert!(r.scrub_json(&mut v));
        assert_eq!(v["k"], "prefix [redacted] suffix [redacted]");
        assert_eq!(v["[redacted]"], json!([1, "[redacted]"]));
        assert!(Redactions::new(["".into()]).is_err());
    }

    #[test]
    fn batch_header_validation_and_error_semantics() {
        assert!(validate_batch_header(&json!({"steps": []})).is_err());
        assert!(validate_batch_header(&json!({"steps": [{"tool": "Batch", "args": {}}]})).is_err());
        assert!(validate_batch_header(&json!({"steps": [{"tool": "Click", "args": {}}], "delay_ms": 2001})).is_err());
        let (steps, delay, stop, obs) = validate_batch_header(&json!({
            "steps": [{"tool": "Click", "args": {"loc": [1, 2]}}],
            "observe": true
        })).unwrap();
        assert_eq!(steps.len(), 1);
        assert_eq!(delay, 50);
        assert!(stop);
        assert!(obs);

        let unv = ActionOutcome::unverifiable("ok", DeliveryUsed::BackgroundUia);
        assert!(!unv.is_error());
        assert_eq!(unv.to_mcp_result()["isError"], false);
        let refu = ActionOutcome::refused("background_unavailable", "no bg", Some(json!({"recommended": "foreground"})));
        assert!(refu.is_error());
        assert_eq!(refu.to_mcp_result()["isError"], true);
    }

    #[test]
    fn class_detection_matches_chromium_and_winforms() {
        assert!(is_chromium_window_class("Chrome_WidgetWin_1"));
        assert!(is_chromium_window_class("Chrome_RenderWidgetHostHWND"));
        assert!(is_chromium_window_class("CefBrowserWindow"));
        assert!(!is_chromium_window_class("Notepad"));
        assert!(is_winforms_class("WindowsForms10.Window.8.app.0.233d2d2_r13_ad1"));
        assert!(!is_winforms_class("Edit"));
    }

    #[test]
    fn foreground_focus_matching_and_refusal_semantics() {
        // Exact match.
        assert!(foreground_matches_target(100, 100, 100, 42, 100, 100, 100, 42));
        // Child target whose top-level root is foreground.
        assert!(foreground_matches_target(101, 100, 100, 42, 100, 100, 100, 42));
        // Foreground child whose root is target.
        assert!(foreground_matches_target(100, 100, 100, 42, 102, 100, 100, 42));
        // Same-PID owned modal popup sharing root owner.
        assert!(foreground_matches_target(100, 100, 100, 42, 200, 200, 100, 42));
        // Different top-level window of same PID (distinct root owner) must NOT match.
        assert!(!foreground_matches_target(100, 100, 100, 42, 300, 300, 300, 42));
        // Unrelated window (e.g. desktop '桌面 1') must NOT match.
        assert!(!foreground_matches_target(100, 100, 100, 42, 999, 999, 999, 77));
        // Null handles never match.
        assert!(!foreground_matches_target(100, 100, 100, 42, 0, 0, 0, 0));
        assert!(!foreground_matches_target(0, 0, 0, 0, 100, 100, 100, 42));

        // Enforcement policy: Auto escalation or explicit hwnd enforce; bare coordinate foreground does not.
        assert!(should_enforce_foreground_focus(DeliveryMode::Auto, false, true));
        assert!(should_enforce_foreground_focus(DeliveryMode::Auto, true, true));
        assert!(should_enforce_foreground_focus(DeliveryMode::Foreground, true, true));
        assert!(!should_enforce_foreground_focus(DeliveryMode::Foreground, false, true));
        assert!(!should_enforce_foreground_focus(DeliveryMode::Background, true, true));
        assert!(!should_enforce_foreground_focus(DeliveryMode::Auto, true, false));

        // Error classification & structured MCP refusal semantics.
        assert_eq!(classify_focus_error("Windows denied focus"), "foreground_focus_denied");
        assert_eq!(classify_focus_error("STALE_HWND"), "stale_hwnd");
        assert_eq!(classify_focus_error("CONTROL_STOPPED: cancelled"), "control_stopped");
        let denied = ActionOutcome::refused("foreground_focus_denied", "denied", None);
        assert!(denied.is_error());
        let mcp = denied.to_mcp_result();
        assert_eq!(mcp["isError"], true);
        let text = mcp["content"][0]["text"].as_str().unwrap();
        assert!(text.contains(r#""effect":"refused""#));
        assert!(text.contains(r#""reason":"foreground_focus_denied""#));
    }
}
