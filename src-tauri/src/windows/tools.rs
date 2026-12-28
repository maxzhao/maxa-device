use super::{
    background::{self, BgAttempt},
    clipboard,
    control::Coordinator,
    cua_compat::{
        self, bound_error_text, map_coordinate_space_to_physical, parse_coordinate_space,
        validate_batch_header, ActionOutcome, BlackPrintWindows, DeliveryMode, DeliveryUsed,
        BATCH_TIMEOUT_SECS,
    },
    input::{self, Input},
    labels::Labels,
    logic,
    recording::RecordingSession,
    virtual_desktop,
};
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    ptr::null_mut,
    sync::Arc,
    time::{Duration, Instant},
};
use windows::Win32::{
    System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED},
    UI::Accessibility::*,
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::ClientToScreen,
    System::Threading::{CreateProcessW, PROCESS_INFORMATION, STARTF_USESHOWWINDOW, STARTUPINFOW},
    UI::WindowsAndMessaging::*,
};

fn text<'a>(a: &'a Value, k: &str, default: &'a str) -> &'a str {
    a[k].as_str().unwrap_or(default)
}

pub(super) fn boolean(a: &Value, k: &str, default: bool) -> Result<bool, String> {
    match &a[k] {
        Value::Null => Ok(default),
        Value::Bool(b) => Ok(*b),
        Value::String(s) if s.eq_ignore_ascii_case("true") => Ok(true),
        Value::String(s) if s.eq_ignore_ascii_case("false") => Ok(false),
        _ => Err(format!("{k} must be true or false")),
    }
}

fn list(v: &Value) -> Result<Value, String> {
    if let Some(s) = v.as_str() {
        serde_json::from_str(s).map_err(|_| "Expected JSON list".into())
    } else {
        Ok(v.clone())
    }
}

fn point(v: &Value) -> Result<[i32; 2], String> {
    let v = list(v)?;
    let a = v
        .as_array()
        .filter(|a| a.len() == 2)
        .ok_or("Point must contain exactly two integers")?;
    let number = |v: &Value| -> Result<i32, String> {
        let n = v
            .as_i64()
            .or_else(|| v.as_str()?.trim().parse().ok())
            .ok_or("Point must contain integers")?;
        i32::try_from(n).map_err(|_| "Coordinate out of range".into())
    };
    Ok([number(&a[0])?, number(&a[1])?])
}

fn titlecase(s: &str) -> String {
    s.split(' ')
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(first) => {
                    first.to_uppercase().collect::<String>() + &c.as_str().to_lowercase()
                }
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn catalog_tools() -> Result<Vec<Value>, String> {
    let cat = crate::native_catalog::respond("windows", &json!({"method":"tools/list"}))?.unwrap();
    Ok(cat["result"]["tools"].as_array().cloned().unwrap_or_default())
}

pub struct Backend {
    pub(super) c: Arc<Coordinator>,
    input: Input,
    pub labels: Labels,
    pub(super) uia: Option<IUIAutomation>,
    pub(super) black_hints: BlackPrintWindows,
    recorder: Option<RecordingSession>,
}

impl Backend {
    pub fn new(c: Arc<Coordinator>) -> Self {
        let uia = unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()
        };
        Self {
            input: Input(c.clone()),
            c,
            labels: Labels::default(),
            uia,
            black_hints: BlackPrintWindows::new(),
            recorder: None,
        }
    }

    pub fn recording_status_json(&self) -> Value {
        self.recorder
            .as_ref()
            .map(|r| r.status_json())
            .unwrap_or_else(|| json!({"recording": false}))
    }

    pub fn force_stop_recording(&mut self, reason: &str) {
        if let Some(rec) = self.recorder.take() {
            let _ = rec.stop(reason);
        }
    }

    fn resolve_loc_and_el(
        &self,
        a: &Value,
        default_hwnd: Option<u64>,
    ) -> Result<([i32; 2], Option<IUIAutomationElement>, Option<usize>), String> {
        let sid = a["snapshot_id"].as_str();
        self.labels.verify_snapshot_id(sid)?;
        if let Some(id) = a["label"].as_i64() {
            let p = self.labels.resolve(id)?;
            let lbl = self.labels.get(id)?;
            return Ok((p, lbl.element.clone(), Some(lbl.window)));
        }
        let raw_pt = point(&a["loc"])?;
        let space = parse_coordinate_space(&a["coordinate_space"])?;
        let p = if let Some(sp) = space {
            if let Some(meta) = self.labels.last_capture() {
                map_coordinate_space_to_physical(raw_pt, sp, meta.delivered, meta.rect)?
            } else if let Some(h) = a["hwnd"].as_u64().or(default_hwnd) {
                let hw = background::validate_target_hwnd(h)?;
                let rect = background::hwnd_rect(hw).ok_or("GetWindowRect failed for hwnd")?;
                map_coordinate_space_to_physical(raw_pt, sp, sp, rect)?
            } else {
                return Err(
                    "coordinate_space requires a prior Snapshot/Screenshot or explicit hwnd".into(),
                );
            }
        } else {
            raw_pt
        };
        Ok((p, None, None))
    }

    fn resolve_target_hwnd(
        &self,
        a: &Value,
        default_hwnd: Option<u64>,
        p: Option<[i32; 2]>,
        label_hwnd: Option<usize>,
    ) -> Result<Option<HWND>, String> {
        if let Some(h) = a["hwnd"].as_u64().or(default_hwnd) {
            return Ok(Some(background::validate_target_hwnd(h)?));
        }
        if let Some(h) = label_hwnd {
            return Ok(Some(background::validate_target_hwnd(h as u64)?));
        }
        Ok(p.and_then(background::root_hwnd_at))
    }

    pub fn call(&mut self, tool: &str, a: &Value, owner: &str) -> Result<Value, String> {
        self.labels.select_owner(owner);
        self.c.checkpoint()?;
        let mut args = if a.is_null() { json!({}) } else { a.clone() };
        let artifact_stage = args
            .as_object_mut()
            .and_then(|m| m.remove("_maxaArtifactStage"))
            .and_then(|v| v.as_str().map(String::from));
        let recording_stage = args
            .as_object_mut()
            .and_then(|m| m.remove("_maxaRecordingStage"))
            .and_then(|v| v.as_str().map(String::from));

        let tools = catalog_tools()?;
        let schema = &tools
            .iter()
            .find(|t| t["name"] == tool)
            .ok_or("Unknown Windows tool")?["inputSchema"];
        if let Err(e) = crate::schema::validate(schema, &args) {
            if self.recorder.as_ref().is_some_and(|r| r.owner == owner) {
                if let Some(rec) = self.recorder.as_mut() {
                    rec.record_preflight_refusal(tool, &args, &e);
                }
            }
            return Err(e);
        }

        match tool {
            "Snapshot" | "Screenshot" => self.observe(tool, &args),
            "ControlStatus" => {
                let mut st: Value = serde_json::from_str(
                    &self.c.status(owner, boolean(&args, "release", false)?),
                )
                .unwrap_or_else(|_| json!({}));
                st["recording"] = self.recording_status_json();
                Ok(json!({"content":[{"type":"text","text":st.to_string()}]}))
            }
            "Clipboard" => self.handle_clipboard(&args, artifact_stage.as_deref()),
            "Recording" => self.handle_recording(&args, owner, recording_stage.as_deref()),
            "Batch" => self.handle_batch(&args, owner, &tools),
            "Click" | "Type" | "Scroll" | "Move" | "Shortcut" | "Menu" => {
                let outcome = self.execute_action(tool, &args, owner, None, None, false)?;
                Ok(outcome.to_mcp_result())
            }
            "MultiSelect" | "MultiEdit" => {
                self.labels.verify_snapshot_id(args["snapshot_id"].as_str())?;
                let res = self.execute_multi(tool, &args, owner)?;
                Ok(res.to_mcp_result())
            }
            "Wait" => {
                let n = args["duration"].as_i64().ok_or("duration required")?;
                if n < 0 {
                    return Err("duration must be nonnegative".into());
                }
                self.c.sleep(Duration::from_secs(n as u64))?;
                Ok(json!({"content":[{"type":"text","text":format!("Waited for {n} seconds.")}]}))
            }
            "Window" => {
                if logic::direct(tool, &args) {
                    self.c.begin(owner)?;
                }
                self.window(&args)
                    .map(|v| json!({"content":[{"type":"text","text":v.to_string()}]}))
            }
            "App" => {
                if logic::direct(tool, &args) {
                    self.c.begin(owner)?;
                }
                self.app(&args)
                    .map(|text| json!({"content":[{"type":"text","text":text}]}))
            }
            _ => Err("Unknown Windows tool".into()),
        }
    }

    fn execute_action(
        &mut self,
        tool: &str,
        a: &Value,
        owner: &str,
        default_hwnd: Option<u64>,
        default_delivery: Option<DeliveryMode>,
        fg_already_held: bool,
    ) -> Result<ActionOutcome, String> {
        let mode = DeliveryMode::parse(
            &a["delivery_mode"],
            default_delivery.unwrap_or(DeliveryMode::Auto),
        )?;
        let sid = a["snapshot_id"].as_str();
        if let Err(e) = self.labels.verify_snapshot_id(sid) {
            if let Some(rec) = self.recorder.as_mut().filter(|r| r.owner == owner) {
                rec.record_preflight_refusal(tool, a, &e);
            }
            return Ok(ActionOutcome::refused("stale_revision", e, None));
        }

        // Resolve coordinates/elements before any input or control period begins.
        let (pt, retained_el, label_hwnd) = match tool {
            "Click" | "Type" | "Move" => match self.resolve_loc_and_el(a, default_hwnd) {
                Ok((p, el, lh)) => (Some(p), el, lh),
                Err(e) => {
                    let code = if e.starts_with("STALE_LABEL") {
                        "stale_label"
                    } else if e.starts_with("STALE_REVISION") {
                        "stale_revision"
                    } else {
                        "invalid_target"
                    };
                    if let Some(rec) = self.recorder.as_mut().filter(|r| r.owner == owner) {
                        rec.record_preflight_refusal(tool, a, &e);
                    }
                    return Ok(ActionOutcome::refused(code, e, None));
                }
            },
            "Scroll" => {
                if !a["label"].is_null() || !a["loc"].is_null() {
                    match self.resolve_loc_and_el(a, default_hwnd) {
                        Ok((p, el, lh)) => (Some(p), el, lh),
                        Err(e) => {
                            let code = if e.starts_with("STALE_LABEL") {
                                "stale_label"
                            } else {
                                "invalid_target"
                            };
                            return Ok(ActionOutcome::refused(code, e, None));
                        }
                    }
                } else {
                    (None, None, None)
                }
            }
            _ => (None, None, None),
        };

        let has_explicit_hwnd =
            a["hwnd"].as_u64().or(default_hwnd).is_some() || label_hwnd.is_some();
        let target_hwnd = match self.resolve_target_hwnd(a, default_hwnd, pt, label_hwnd) {
            Ok(h) => h,
            Err(e) => {
                return Ok(ActionOutcome::refused("stale_hwnd", e, None));
            }
        };

        // Check desktop availability before dispatching.
        if let Err(e) = super::desktop::current() {
            return Ok(ActionOutcome::refused("desktop_unavailable", e, None));
        }

        // Start turn evidence if owned recording is active.
        let pending_turn = if self.recorder.as_ref().is_some_and(|r| r.owner == owner) {
            self.recorder
                .as_mut()
                .and_then(|r| r.begin_turn(&self.c, target_hwnd.map(|h| h as usize), pt))
        } else {
            None
        };

        let outcome = if tool == "Menu" {
            let Some(hwnd) = target_hwnd else {
                return Ok(ActionOutcome::refused("stale_hwnd", "Menu requires valid hwnd", None));
            };
            let path: Vec<String> = a["path"]
                .as_array()
                .ok_or("path array required")?
                .iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect();
            background::invoke_menu(&self.c, self.uia.as_ref(), &self.input, owner, hwnd, &path, mode)?
        } else {
            self.dispatch_single_action(
                tool,
                a,
                owner,
                mode,
                target_hwnd,
                has_explicit_hwnd,
                pt,
                retained_el,
                fg_already_held,
            )?
        };

        if let Some(turn) = pending_turn {
            if let Some(rec) = self.recorder.as_mut() {
                rec.finish_turn(
                    &self.c,
                    turn,
                    tool,
                    a,
                    outcome.delivery_used.as_str(),
                    outcome.effect.as_str(),
                    &outcome.summary,
                    pt,
                    false,
                    None,
                );
                if rec.quota_hit() {
                    self.force_stop_recording("limit_reached");
                }
            }
        }
        if !fg_already_held && outcome.refusal_code == Some("foreground_focus_denied") {
            self.c.end();
        }
        Ok(outcome)
    }

    fn dispatch_single_action(
        &self,
        tool: &str,
        a: &Value,
        owner: &str,
        mode: DeliveryMode,
        target_hwnd: Option<HWND>,
        has_explicit_hwnd: bool,
        pt: Option<[i32; 2]>,
        retained_el: Option<IUIAutomationElement>,
        fg_already_held: bool,
    ) -> Result<ActionOutcome, String> {
        let mut escalated_reason: Option<String> = None;

        // 1. Background-first attempt (when mode != Foreground).
        if mode != DeliveryMode::Foreground {
            let bg = match tool {
                "Click" => {
                    if let (Some(hwnd), Some(p)) = (target_hwnd, pt) {
                        background::try_bg_click(
                            &self.c,
                            self.uia.as_ref(),
                            hwnd,
                            retained_el.as_ref(),
                            p,
                            text(a, "button", "left"),
                            a["clicks"].as_i64().unwrap_or(1),
                        )
                    } else {
                        BgAttempt::Unavailable {
                            code: "background_unavailable",
                            reason: "no target window resolved for background click".into(),
                        }
                    }
                }
                "Type" => {
                    if let (Some(hwnd), Some(p)) = (target_hwnd, pt) {
                        background::try_bg_type(
                            &self.c,
                            self.uia.as_ref(),
                            hwnd,
                            retained_el.as_ref(),
                            p,
                            text(a, "text", ""),
                            boolean(a, "clear", false)?,
                            text(a, "caret_position", "idle"),
                            boolean(a, "press_enter", false)?,
                        )
                    } else {
                        BgAttempt::Unavailable {
                            code: "background_unavailable",
                            reason: "no target window resolved for background type".into(),
                        }
                    }
                }
                "Scroll" => {
                    if let Some(hwnd) = target_hwnd {
                        background::try_bg_scroll(
                            &self.c,
                            self.uia.as_ref(),
                            hwnd,
                            retained_el.as_ref(),
                            pt,
                            text(a, "type", "vertical") == "horizontal",
                            text(a, "direction", "down"),
                            a["wheel_times"].as_i64().unwrap_or(1),
                        )
                    } else {
                        BgAttempt::Unavailable {
                            code: "background_unavailable",
                            reason: "no target window resolved for background scroll".into(),
                        }
                    }
                }
                "Shortcut" => {
                    if let Some(hwnd) = target_hwnd {
                        background::try_bg_shortcut(&self.c, hwnd, text(a, "shortcut", ""))
                    } else {
                        BgAttempt::Unavailable {
                            code: "background_unavailable",
                            reason: "Shortcut without explicit hwnd uses foreground delivery".into(),
                        }
                    }
                }
                "Move" => BgAttempt::Unavailable {
                    code: "background_unavailable",
                    reason: "pointer Move/drag requires foreground delivery".into(),
                },
                _ => BgAttempt::Unavailable {
                    code: "background_unavailable",
                    reason: format!("{tool} requires foreground delivery"),
                },
            };

            match bg {
                BgAttempt::Done(outcome) => return Ok(outcome),
                BgAttempt::Unavailable { code, reason } => {
                    if mode == DeliveryMode::Background || code == "elevation_blocked" {
                        let esc = if code == "background_unavailable" {
                            Some(json!({"recommended": "foreground", "reason": reason}))
                        } else {
                            None
                        };
                        return Ok(ActionOutcome::refused(code, reason, esc));
                    }
                    escalated_reason = Some(reason);
                }
            }
        }

        // 2. Foreground execution path (existing Coordinator hooks + windows/input.rs!).
        if !fg_already_held {
            if let Err(e) = self.c.begin(owner) {
                let code = if e.contains("USER_CONTROL") {
                    "user_control"
                } else {
                    "desktop_unavailable"
                };
                return Ok(ActionOutcome::refused(code, e, None));
            }
        }
        if let Err(e) = self.validate_labels(a) {
            return Ok(ActionOutcome::refused("stale_label", e, None));
        }

        let prev_fg = unsafe { GetForegroundWindow() };
        if cua_compat::should_enforce_foreground_focus(mode, has_explicit_hwnd, target_hwnd.is_some())
        {
            let hwnd = target_hwnd.unwrap();
            if !background::foreground_matches(hwnd, prev_fg) {
                if let Err(e) = background::focus_verified(Some(&self.c), hwnd) {
                    let code = cua_compat::classify_focus_error(&e);
                    return Ok(ActionOutcome::refused(
                        code,
                        format!(
                            "Refused foreground {tool} because target window did not gain focus: {e}"
                        ),
                        None,
                    ));
                }
            }
        }
        let probe = target_hwnd.map(|h| background::WindowProbe::capture(h, pt));
        let summary_res: Result<String, String> = match tool {
            "Click" => {
                let p = pt.ok_or("Click requires loc or label")?;
                input::validate(p)?;
                let clicks = a["clicks"].as_i64().unwrap_or(1);
                let button = text(a, "button", "left");
                self.input.click(p, button, clicks)?;
                let count = match clicks {
                    0 => "Hover".into(),
                    1 => "Single".into(),
                    2 => "Double".into(),
                    3 => "Triple".into(),
                    _ => format!("{clicks}x"),
                };
                Ok(format!("{count} {button} clicked at ({},{}).", p[0], p[1]))
            }
            "Type" => {
                let p = pt.ok_or("Type requires loc or label")?;
                input::validate(p)?;
                self.type_text(
                    p,
                    text(a, "text", ""),
                    boolean(a, "clear", false)?,
                    text(a, "caret_position", "idle"),
                    boolean(a, "press_enter", false)?,
                )
            }
            "Shortcut" => {
                let s = text(a, "shortcut", "");
                self.input.shortcut(s)?;
                Ok(format!("Pressed {s}."))
            }
            "Move" => {
                let p = pt.ok_or("Move requires loc or label")?;
                input::validate(p)?;
                let drag = boolean(a, "drag", false)?;
                if !drag && (!a["from_loc"].is_null() || !a["duration"].is_null()) {
                    return Err("from_loc and duration require drag=True".into());
                }
                if drag {
                    let from = if a["from_loc"].is_null() {
                        None
                    } else {
                        Some(point(&a["from_loc"])?)
                    };
                    let d = if a["duration"].is_null() {
                        None
                    } else {
                        let d = a["duration"]
                            .as_f64()
                            .or_else(|| a["duration"].as_str()?.parse().ok())
                            .ok_or("duration must be finite")?;
                        if !d.is_finite() || !(0.0..=10.0).contains(&d) {
                            return Err("duration must be between 0 and 10 seconds".into());
                        }
                        Some(d)
                    };
                    let start = self.input.drag(p, from, d)?;
                    Ok(format!(
                        "Dragged from ({},{}) to ({},{}){}.",
                        start[0],
                        start[1],
                        p[0],
                        p[1],
                        d.map(|d| format!(" over {d:.3} seconds"))
                            .unwrap_or_default()
                    ))
                } else {
                    self.input.move_to(p)?;
                    Ok(format!("Moved the mouse pointer to ({},{}).", p[0], p[1]))
                }
            }
            "Scroll" => {
                if let Some(p) = pt {
                    input::validate(p)?;
                    self.input.move_to(p)?;
                }
                let kind = text(a, "type", "vertical");
                let direction = text(a, "direction", "down");
                let n = a["wheel_times"].as_i64().unwrap_or(1);
                self.input.scroll(kind == "horizontal", direction, n)?;
                let at = pt
                    .map(|p| format!("({},{})", p[0], p[1]))
                    .unwrap_or("the current mouse position".into());
                Ok(format!(
                    "Scrolled {kind} {direction} by {n} wheel times at {at}."
                ))
            }
            _ => Err("Unsupported foreground action".into()),
        };

        let restored = if mode == DeliveryMode::Auto && escalated_reason.is_some() {
            if let Some(hwnd) = target_hwnd {
                if !background::foreground_matches(hwnd, prev_fg) {
                    Some(background::restore_foreground_best_effort(&self.c, prev_fg, hwnd))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let summary = summary_res?;
        let outcome = if let Some(pr) = probe {
            if let Some((kind, detail)) = pr.verify_changed(&self.c, 150) {
                ActionOutcome::confirmed(summary, DeliveryUsed::Foreground, kind, detail)
            } else if summary.contains("Field reads back '") && !summary.contains("Warning:") {
                ActionOutcome::confirmed(
                    summary,
                    DeliveryUsed::Foreground,
                    "value_readback",
                    "foreground readback confirmed typed text",
                )
            } else {
                ActionOutcome::unverifiable(summary, DeliveryUsed::Foreground)
            }
        } else {
            ActionOutcome::unverifiable(summary, DeliveryUsed::Foreground)
        };
        Ok(outcome.with_focus_restored(restored))
    }

    fn execute_multi(
        &mut self,
        tool: &str,
        a: &Value,
        owner: &str,
    ) -> Result<ActionOutcome, String> {
        let edit = tool == "MultiEdit";
        let points = self.batch(a, edit)?;
        self.c.begin(owner)?;
        self.validate_labels(a)?;
        if !edit {
            let ctrl = boolean(a, "press_ctrl", true)?;
            if ctrl {
                self.c.hold(0x11, false, true)?;
            }
            let r: Result<String, String> = (|| {
                for (p, _) in &points {
                    self.validate_labels(a)?;
                    self.input.click(*p, "left", 1)?;
                    self.c.sleep(Duration::from_millis(100))?;
                }
                Ok(format!(
                    "Multi-selected elements at:\n{}",
                    points
                        .iter()
                        .map(|(p, _)| format!("({},{})", p[0], p[1]))
                        .collect::<Vec<_>>()
                        .join("\n")
                ))
            })();
            if ctrl {
                let _ = self.c.hold(0x11, false, false);
            }
            return Ok(ActionOutcome::unverifiable(r?, DeliveryUsed::Foreground));
        }
        let mut warnings = Vec::new();
        for (p, t) in &points {
            self.c.checkpoint()?;
            self.validate_labels(a)?;
            let note = self.type_text(*p, t, true, "idle", false)?;
            if let Some(at) = note.find("Warning:") {
                warnings.push(note[at..].to_string());
            }
        }
        let result = format!(
            "Multi-edited elements at: {}",
            points
                .iter()
                .map(|(p, t)| format!("({},{}) with text '{t}'", p[0], p[1]))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let summary = if warnings.is_empty() {
            result
        } else {
            format!("{result}\n{}", warnings.join("\n"))
        };
        Ok(ActionOutcome::unverifiable(summary, DeliveryUsed::Foreground))
    }

    fn handle_batch(
        &mut self,
        a: &Value,
        owner: &str,
        catalog: &[Value],
    ) -> Result<Value, String> {
        // Atomic preflight of all 1..=64 steps before any side effect or control period.
        let (steps, delay_ms, stop_on_error, observe) = match validate_batch_header(a) {
            Ok(v) => v,
            Err(e) => {
                return Ok(json!({
                    "isError": true,
                    "content": [{"type": "text", "text": format!("{e}\n{}", json!({"executed_steps": 0, "failed_step": null, "steps": []}))}],
                }));
            }
        };
        let default_hwnd = a["hwnd"].as_u64();
        let default_delivery = DeliveryMode::parse(&a["delivery_mode"], DeliveryMode::Auto)
            .map_err(|e| format!("INVALID_BATCH: {e}"))?;
        for (idx, step) in steps.iter().enumerate() {
            let tool = step["tool"].as_str().unwrap_or("");
            let sargs = &step["args"];
            let schema = &catalog
                .iter()
                .find(|t| t["name"] == tool)
                .ok_or_else(|| format!("INVALID_BATCH: step {idx} unknown tool {tool}"))?["inputSchema"];
            if let Err(e) = crate::schema::validate(schema, sargs) {
                return Ok(json!({
                    "isError": true,
                    "content": [{"type": "text", "text": format!("INVALID_BATCH: step {idx} ({tool}): {e}\n{}", json!({"executed_steps": 0, "failed_step": idx, "steps": []}))}],
                }));
            }
            if let Err(e) = self.labels.verify_snapshot_id(sargs["snapshot_id"].as_str()) {
                return Ok(json!({
                    "isError": true,
                    "content": [{"type": "text", "text": format!("INVALID_BATCH: step {idx} ({tool}): {e}\n{}", json!({"executed_steps": 0, "failed_step": idx, "steps": []}))}],
                }));
            }
            if let Some(lbl) = sargs["label"].as_i64() {
                if let Err(e) = self.labels.get(lbl) {
                    return Ok(json!({
                        "isError": true,
                        "content": [{"type": "text", "text": format!("INVALID_BATCH: step {idx} ({tool}): {e}\n{}", json!({"executed_steps": 0, "failed_step": idx, "steps": []}))}],
                    }));
                }
            }
        }

        let started = Instant::now();
        let mut fg_held = false;
        let mut results = Vec::with_capacity(steps.len());
        let mut failed_step: Option<usize> = None;
        let mut error_head: Option<String> = None;

        for (idx, step) in steps.iter().enumerate() {
            if started.elapsed() >= Duration::from_secs(BATCH_TIMEOUT_SECS) {
                failed_step = Some(idx);
                error_head = Some(format!(
                    "BATCH_TIMEOUT: exceeded {BATCH_TIMEOUT_SECS}s before step {idx}"
                ));
                break;
            }
            if let Err(e) = self.c.checkpoint() {
                failed_step = Some(idx);
                error_head = Some(format!("CONTROL_STOPPED before step {idx}: {e}"));
                break;
            }
            let tool = step["tool"].as_str().unwrap_or("");
            let sargs = &step["args"];
            let step_mode = DeliveryMode::parse(&sargs["delivery_mode"], default_delivery)?;
            if step_mode == DeliveryMode::Foreground && !fg_held {
                if let Err(e) = self.c.begin(owner) {
                    failed_step = Some(idx);
                    error_head = Some(format!("step {idx} ({tool}) failed acquiring foreground control: {e}"));
                    break;
                }
                fg_held = true;
            }
            let outcome = self.execute_action(
                tool,
                sargs,
                owner,
                default_hwnd,
                Some(default_delivery),
                fg_held,
            )?;
            if outcome.delivery_used == DeliveryUsed::Foreground {
                fg_held = true;
            }
            let is_err = outcome.is_error();
            results.push(json!({
                "index": idx,
                "tool": tool,
                "delivery_used": outcome.delivery_used.as_str(),
                "effect": outcome.effect.as_str(),
                "summary": outcome.summary,
                "reason": outcome.refusal_code,
            }));
            if is_err {
                failed_step = Some(idx);
                error_head = Some(format!(
                    "Batch stopped at step {idx} ({tool}): {}",
                    outcome.summary
                ));
                if stop_on_error {
                    if fg_held && outcome.refusal_code == Some("foreground_focus_denied") {
                        self.c.end();
                    }
                    break;
                }
            }
            if idx + 1 < steps.len() && delay_ms > 0 {
                if let Err(e) = self.c.sleep(Duration::from_millis(delay_ms)) {
                    failed_step = Some(idx + 1);
                    error_head = Some(format!("CONTROL_STOPPED during batch delay: {e}"));
                    break;
                }
            }
        }

        let summary_json = json!({
            "executed_steps": results.len(),
            "total_steps": steps.len(),
            "failed_step": failed_step,
            "steps": results,
        });
        let header = if let Some(err) = &error_head {
            bound_error_text(err)
        } else {
            format!("Completed {}/{} batch steps.", results.len(), steps.len())
        };
        let mut content = vec![json!({
            "type": "text",
            "text": format!("{header}\n{summary_json}"),
        })];
        if observe {
            let mut obs_args = json!({"use_vision": true});
            if let Some(h) = default_hwnd {
                obs_args["hwnd"] = json!(h);
            }
            if let Ok(obs) = self.observe("Snapshot", &obs_args) {
                if let Some(items) = obs["content"].as_array() {
                    content.extend(items.clone());
                }
            }
        }
        Ok(json!({
            "isError": failed_step.is_some(),
            "content": content,
        }))
    }

    fn handle_clipboard(
        &mut self,
        a: &Value,
        artifact_stage: Option<&str>,
    ) -> Result<Value, String> {
        match text(a, "mode", "") {
            "get" => {
                let include_image = boolean(a, "include_image", false)?;
                let rich = clipboard::get_rich(include_image)?;
                let mut payload = json!({
                    "formats": rich.formats,
                    "text": rich.text,
                    "files": rich.files,
                    "has_image": rich.has_image,
                    "image_size": rich.image_size,
                });
                if include_image {
                    if let (Some(png), Some(stage)) = (rich.image_png, artifact_stage) {
                        std::fs::write(stage, &png)
                            .map_err(|e| format!("write clipboard artifact failed: {e}"))?;
                        payload["image_bytes"] = json!(png.len());
                        payload["image_mime"] = json!("image/png");
                    }
                }
                Ok(json!({"content":[{"type":"text","text":payload.to_string()}]}))
            }
            "set" => {
                let has_text = !a["text"].is_null();
                let has_img = !a["image_path"].is_null();
                let has_files = !a["files"].is_null();
                let count = (has_text as u8) + (has_img as u8) + (has_files as u8);
                if count != 1 {
                    return Err(
                        "Clipboard mode='set' requires exactly one of text, image_path, or files"
                            .into(),
                    );
                }
                let kind = text(a, "kind", "auto");
                if has_text && matches!(kind, "auto" | "text") {
                    let s = a["text"].as_str().ok_or("text required")?;
                    clipboard::set(s)?;
                    Ok(json!({"content":[{"type":"text","text":format!("Clipboard set to: {s}")}]}))
                } else if has_img && matches!(kind, "auto" | "image") {
                    let path = a["image_path"].as_str().ok_or("image_path required")?;
                    let [w, h] = clipboard::set_image(path)?;
                    Ok(json!({"content":[{"type":"text","text":json!({"kind":"image","width":w,"height":h,"formats":["CF_DIBV5","PNG"]}).to_string()}]}))
                } else if has_files && matches!(kind, "auto" | "files") {
                    let written = clipboard::set_files(&a["files"])?;
                    Ok(json!({"content":[{"type":"text","text":json!({"kind":"files","files":written,"formats":["CF_HDROP"]}).to_string()}]}))
                } else {
                    Err(format!("kind='{kind}' does not match provided clipboard payload"))
                }
            }
            _ => Err("Unsupported clipboard mode".into()),
        }
    }

    fn handle_recording(
        &mut self,
        a: &Value,
        owner: &str,
        recording_stage: Option<&str>,
    ) -> Result<Value, String> {
        match text(a, "mode", "") {
            "status" => Ok(json!({"content":[{"type":"text","text":self.recording_status_json().to_string()}]})),
            "start" => {
                if self.recorder.is_some() {
                    return Err("A recording session is already active; stop it first".into());
                }
                let record_video = boolean(a, "record_video", false)?;
                let include_ui_tree = boolean(a, "include_ui_tree", true)?;
                let redact_values: Vec<String> = match &a["redact_values"] {
                    Value::Null => Vec::new(),
                    Value::Array(arr) => arr
                        .iter()
                        .map(|v| {
                            v.as_str()
                                .map(String::from)
                                .ok_or("redact_values entries must be strings".to_string())
                        })
                        .collect::<Result<_, _>>()?,
                    _ => return Err("redact_values must be an array of strings".into()),
                };
                let (dir, is_private) = if let Some(d) = a["output_dir"].as_str().filter(|s| !s.is_empty()) {
                    let p = PathBuf::from(d);
                    if !p.is_absolute() {
                        return Err("output_dir must be an absolute path on the host".into());
                    }
                    (p, false)
                } else if let Some(stage) = recording_stage {
                    (PathBuf::from(stage), true)
                } else {
                    return Err("output_dir is required for standalone recording".into());
                };
                let session = RecordingSession::start(
                    owner.into(),
                    dir,
                    is_private,
                    record_video,
                    include_ui_tree,
                    redact_values,
                )?;
                let status = session.status_json();
                self.recorder = Some(session);
                Ok(json!({"content":[{"type":"text","text":status.to_string()}]}))
            }
            "stop" => {
                let Some(rec) = self.recorder.as_ref() else {
                    return Ok(json!({"content":[{"type":"text","text":json!({"recording":false,"stopped_reason":"not_recording"}).to_string()}]}));
                };
                if rec.owner != owner {
                    return Err("PERMISSION_DENIED: active recording belongs to another owner".into());
                }
                let rec = self.recorder.take().unwrap();
                let res = rec.stop("user_stopped");
                Ok(json!({"content":[{"type":"text","text":res.to_string()}]}))
            }
            _ => Err("Unsupported Recording mode".into()),
        }
    }

    fn validate_labels(&self, a: &Value) -> Result<(), String> {
        if let Some(label) = a["label"].as_i64() {
            self.labels.resolve(label)?;
        }
        if !a["labels"].is_null() {
            let labels = list(&a["labels"])?;
            for row in labels.as_array().ok_or("labels must be a list")? {
                let id = if row.is_array() { &row[0] } else { row };
                self.labels
                    .resolve(id.as_i64().ok_or("label must be integer")?)?;
            }
        }
        self.c.checkpoint()
    }

    fn batch(&self, a: &Value, edit: bool) -> Result<Vec<([i32; 2], String)>, String> {
        if a["locs"].is_null() && a["labels"].is_null() {
            return Err("Either locs or labels must be provided.".into());
        }
        let mut out = vec![];
        if !a["locs"].is_null() {
            let v = list(&a["locs"])?;
            for row in v.as_array().ok_or("locs must be a list")? {
                if edit {
                    let r = row
                        .as_array()
                        .filter(|r| r.len() == 3)
                        .ok_or("Each loc must be [x,y,text]")?;
                    out.push((
                        point(&json!([r[0], r[1]]))?,
                        r[2].as_str().ok_or("text must be string")?.into(),
                    ));
                } else {
                    out.push((point(row)?, String::new()));
                }
            }
        }
        if !a["labels"].is_null() {
            let v = list(&a["labels"])?;
            for row in v.as_array().ok_or("labels must be a list")? {
                if edit {
                    let r = row
                        .as_array()
                        .filter(|r| r.len() == 2)
                        .ok_or("Each label must be [label,text]")?;
                    out.push((
                        self.labels
                            .resolve(r[0].as_i64().ok_or("label must be integer")?)?,
                        r[1].as_str().ok_or("text must be string")?.into(),
                    ));
                } else {
                    out.push((
                        self.labels
                            .resolve(row.as_i64().ok_or("label must be integer")?)?,
                        String::new(),
                    ));
                }
            }
        }
        for (p, _) in &out {
            input::validate(*p)?;
        }
        Ok(out)
    }

    fn focused(&self) -> Option<IUIAutomationElement> {
        unsafe { self.uia.as_ref()?.GetFocusedElement().ok() }
    }

    fn value(e: &IUIAutomationElement) -> Option<String> {
        unsafe {
            if e.CurrentIsPassword().ok()?.as_bool() {
                return None;
            }
            if let Ok(p) = e.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) {
                return p.CurrentValue().ok().map(|s| s.to_string());
            }
            let hwnd = e.CurrentNativeWindowHandle().ok()?.0;
            let class = e.CurrentClassName().ok()?.to_string().to_lowercase();
            if hwnd.is_null() || !class.contains("edit") {
                return None;
            }
            let mut length = 0usize;
            if SendMessageTimeoutW(
                hwnd as HWND,
                WM_GETTEXTLENGTH,
                0,
                0,
                SMTO_ABORTIFHUNG,
                500,
                &mut length,
            ) == 0
            {
                return None;
            }
            let mut buffer = vec![0u16; length.min(1_000_000) + 1];
            let mut read = 0usize;
            if SendMessageTimeoutW(
                hwnd as HWND,
                WM_GETTEXT,
                buffer.len(),
                buffer.as_mut_ptr() as isize,
                SMTO_ABORTIFHUNG,
                500,
                &mut read,
            ) == 0
            {
                return None;
            }
            Some(String::from_utf16_lossy(&buffer[..read.min(buffer.len())]))
        }
    }

    fn multiline(e: &IUIAutomationElement) -> bool {
        unsafe {
            if e.CurrentControlType().ok() == Some(UIA_DocumentControlTypeId) {
                return true;
            }
            if let (Ok(h), Ok(class)) = (e.CurrentNativeWindowHandle(), e.CurrentClassName()) {
                return !h.0.is_null()
                    && class.to_string().to_lowercase().contains("edit")
                    && GetWindowLongW(h.0 as HWND, GWL_STYLE) & 4 != 0;
            }
            false
        }
    }

    fn editable(e: &IUIAutomationElement) -> bool {
        unsafe {
            matches!(
                e.CurrentControlType().ok(),
                Some(kind) if kind == UIA_EditControlTypeId || kind == UIA_DocumentControlTypeId
            ) || e
                .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                .and_then(|p| p.CurrentIsReadOnly())
                .is_ok_and(|b| !b.as_bool())
        }
    }

    fn describe(e: &IUIAutomationElement) -> String {
        unsafe {
            let kind = if e.CurrentControlType().ok() == Some(UIA_DocumentControlTypeId) {
                "DocumentControl"
            } else if e.CurrentControlType().ok() == Some(UIA_EditControlTypeId) {
                "EditControl"
            } else {
                "Control"
            };
            let name = e.CurrentName().map(|s| s.to_string()).unwrap_or_default();
            format!("{kind} '{}'", name.chars().take(40).collect::<String>())
        }
    }

    fn type_text(
        &self,
        p: [i32; 2],
        text: &str,
        clear: bool,
        caret: &str,
        enter: bool,
    ) -> Result<String, String> {
        self.input.click(p, "left", 1)?;
        self.c.sleep(Duration::from_millis(100))?;
        let mut target = self.focused();
        let multi = target.as_ref().is_some_and(Self::multiline);
        let mut notes = vec![];
        if caret != "idle" {
            let clicked = unsafe {
                self.uia.as_ref().and_then(|u| {
                    u.ElementFromPoint(windows::Win32::Foundation::POINT { x: p[0], y: p[1] })
                        .ok()
                })
            };
            let same = match (&self.uia, &target, &clicked) {
                (Some(u), Some(t), Some(e)) => unsafe {
                    u.CompareElements(t, e).is_ok_and(|b| b.as_bool())
                },
                _ => false,
            };
            let key = if caret == "start" { 0x24 } else { 0x23 };
            if multi && same {
                self.input.chord(&[0x11, key])?;
            } else {
                self.input.key(key)?;
            }
        }
        if clear {
            self.c.sleep(Duration::from_millis(100))?;
            target = self.focused();
            if target.as_ref().is_some_and(|e| !Self::editable(e)) {
                notes.push(format!("Warning: did not clear: the focused element is {}, not a text field. The text was typed there; check where it landed.",Self::describe(target.as_ref().unwrap())));
            } else {
                let multi = target.as_ref().is_some_and(Self::multiline);
                if multi {
                    self.input.chord(&[0x11, 0x24])?;
                    self.input.chord(&[0x11, 0x10, 0x23])?;
                } else {
                    self.input.key(0x24)?;
                    self.input.chord(&[0x10, 0x23])?;
                }
                self.input.key(8)?;
                self.c.sleep(Duration::from_millis(60))?;
                let mut how = if multi {
                    "Ctrl+Home, Ctrl+Shift+End, Backspace".to_string()
                } else {
                    "Home, Shift+End, Backspace".to_string()
                };
                if let Some(e) = target.as_ref() {
                    if Self::value(e).is_some_and(|s| !s.is_empty()) {
                        unsafe {
                            if let Ok(pattern) = e.GetCurrentPatternAs::<IUIAutomationValuePattern>(
                                UIA_ValuePatternId,
                            ) {
                                if pattern.CurrentIsReadOnly().is_ok_and(|b| !b.as_bool()) {
                                    self.c.checkpoint()?;
                                    if pattern.SetValue(&windows::core::BSTR::from("")).is_ok() {
                                        how.push_str(", then UIA ValuePattern");
                                    }
                                }
                            }
                        }
                    }
                    if Self::value(e).is_some_and(|s| !s.is_empty()) {
                        notes.push(format!(
                            "Warning: {} still held text after clearing ({how}).",
                            Self::describe(e)
                        ));
                    } else {
                        notes.push(format!("Cleared {} with {how}.", Self::describe(e)));
                    }
                } else {
                    notes.push(format!("Cleared with {how} (focused element unknown)."));
                }
            }
        }
        if logic::paste_path(text) {
            self.c.checkpoint()?;
            let prior = clipboard::Snapshot::save_and_set(text)?;
            let r = (|| {
                self.c.sleep(Duration::from_millis(50))?;
                self.input.chord(&[0x11, 0x56])?;
                self.c.sleep(Duration::from_millis(100))
            })();
            let restored = prior.restore_if_unchanged(text);
            restored?;
            r?;
        } else {
            for ch in text.chars() {
                self.input.unicode(ch)?;
                self.c.sleep(Duration::from_millis(40))?;
            }
        }
        let current = self.focused();
        let moved = match (&self.uia, &target, &current) {
            (Some(u), Some(t), Some(n)) => unsafe {
                u.CompareElements(t, n).is_ok_and(|b| !b.as_bool())
            },
            _ => false,
        };
        if moved {
            notes.push(format!(
                "Warning: focus moved to {} while typing; some keystrokes may have gone there.",
                Self::describe(current.as_ref().unwrap())
            ));
        } else if let Some(e) = target.as_ref().or(current.as_ref()) {
            if let Some(v) = Self::value(e) {
                let shown = v.chars().take(200).collect::<String>()
                    + if v.chars().count() > 200 { "…" } else { "" };
                if clear || !Self::multiline(e) {
                    if !text.contains(['\n', '\t', '{', '}'])
                        && ((clear && v != text) || (!clear && !v.contains(text)))
                    {
                        notes.push(format!(
                            "Warning: the field reads back '{shown}', not the typed text."
                        ));
                    } else {
                        notes.push(format!("Field reads back '{shown}'."));
                    }
                }
            }
        }
        if enter {
            self.input.key(13)?;
        }
        Ok(format!(
            "Typed {text} at ({},{}).{}",
            p[0],
            p[1],
            if notes.is_empty() {
                String::new()
            } else {
                format!(" {}", notes.join(" "))
            }
        ))
    }

    fn window(&self, a: &Value) -> Result<Value, String> {
        unsafe {
            let mode = text(a, "mode", "");
            if mode == "list" {
                return Ok(json!({"windows":windows()}));
            }
            if matches!(mode, "desktops" | "switch_desktop") {
                self.c.checkpoint()?;
                return virtual_desktop::execute(mode, None, a["desktop_id"].as_str());
            }
            let hwnd = a["hwnd"].as_u64().ok_or("hwnd required")? as usize as HWND;
            let info = window_info(hwnd)?;
            if mode == "query" {
                if !a["process_id"].is_null() && a["process_id"] != info["processId"] {
                    return Err("STALE_HWND: process ownership changed; query again".into());
                }
                return Ok(info);
            }
            if a["process_id"].as_u64() != info["processId"].as_u64() {
                return Err("STALE_HWND: process ownership changed; query again".into());
            }
            self.c.checkpoint()?;
            match mode {
                "focus" => {
                    background::focus_verified(Some(&self.c), hwnd)?;
                    window_info(hwnd)
                }
                "move" => {
                    let r = list(&a["rect"])?;
                    let r = r
                        .as_array()
                        .filter(|r| r.len() == 4)
                        .ok_or("rect must be [left,top,right,bottom]")?;
                    let tl = point(&json!([r[0], r[1]]))?;
                    let br = point(&json!([r[2], r[3]]))?;
                    if br[0] <= tl[0] || br[1] <= tl[1] {
                        return Err("rect must have positive extent".into());
                    }
                    if SetWindowPos(
                        hwnd,
                        null_mut(),
                        tl[0],
                        tl[1],
                        br[0] - tl[0],
                        br[1] - tl[1],
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    ) == 0
                    {
                        return Err("Window move failed".into());
                    }
                    window_info(hwnd)
                }
                "click" => {
                    if IsWindowVisible(hwnd) == 0
                        || IsIconic(hwnd) != 0
                        || GetForegroundWindow() != hwnd
                    {
                        return Err("Window is not an active visible input target".into());
                    }
                    let p = point(&a["point"])?;
                    let mut rect: RECT = std::mem::zeroed();
                    if GetClientRect(hwnd, &mut rect) == 0
                        || p[0] < 0
                        || p[1] < 0
                        || p[0] >= rect.right
                        || p[1] >= rect.bottom
                    {
                        return Err("Point is outside the client area".into());
                    }
                    let mut screen = POINT { x: p[0], y: p[1] };
                    if ClientToScreen(hwnd, &mut screen) == 0 {
                        return Err("ClientToScreen failed".into());
                    }
                    if GetAncestor(WindowFromPoint(screen), GA_ROOT) != hwnd {
                        return Err("Window point is occluded; input refused".into());
                    }
                    self.input.click([screen.x, screen.y], "left", 1)?;
                    Ok(json!({"hwnd":hwnd as usize,"screenPoint":[screen.x,screen.y],"result":""}))
                }
                "move_desktop" => {
                    let d = virtual_desktop::execute(mode, Some(hwnd), a["desktop_id"].as_str())?;
                    let mut info = window_info(hwnd)?;
                    info["desktopId"] = d["desktopId"].clone();
                    Ok(info)
                }
                _ => Err("Unsupported Window mode".into()),
            }
        }
    }

    fn app(&self, a: &Value) -> Result<String, String> {
        let mode = text(a, "mode", "launch");
        let bg_launch = boolean(a, "background", false)?;
        if mode != "launch_executable"
            && ["executable", "args", "cwd"]
                .iter()
                .any(|k| !a[k].is_null())
        {
            return Err("executable, args, and cwd require mode=launch_executable".into());
        }
        if mode == "launch_executable" {
            if ["name", "window_loc", "window_size"]
                .iter()
                .any(|k| !a[k].is_null())
            {
                return Err(
                    "name, window_loc, window_size are not supported for launch_executable".into(),
                );
            }
            let exe = PathBuf::from(a["executable"].as_str().ok_or("executable required")?)
                .canonicalize()
                .map_err(|e| format!("Executable does not exist: {e}"))?;
            if !exe.is_file() {
                return Err("executable must be a file".into());
            }
            let exe_clean = cua_compat::strip_verbatim_prefix(&exe.to_string_lossy());
            let args = if a["args"].is_null() {
                json!([])
            } else {
                list(&a["args"])?
            };
            let args: Vec<String> = args
                .as_array()
                .ok_or("args must be list of strings")?
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(String::from)
                        .ok_or("args must contain strings")
                })
                .collect::<Result<_, _>>()?;
            let cwd = if let Some(s) = a["cwd"].as_str() {
                let p = PathBuf::from(s).canonicalize().map_err(|e| e.to_string())?;
                if !p.is_dir() {
                    return Err("cwd must be directory".into());
                }
                Some(cua_compat::strip_verbatim_prefix(&p.to_string_lossy()))
            } else {
                None
            };
            self.c.checkpoint()?;
            let pid = if bg_launch {
                spawn_no_activate(&exe_clean, &args, cwd.as_deref())?
            } else {
                use std::os::windows::process::CommandExt;
                let mut c = std::process::Command::new(&exe_clean);
                c.creation_flags(0x01000000);
                c.args(&args);
                if let Some(d) = &cwd {
                    c.current_dir(d);
                }
                c.stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .map_err(|e| e.to_string())?
                    .id()
            };
            return Ok(
                json!({"pid":pid,"executable":exe_clean,"args":args,"cwd":cwd,"background":bg_launch})
                    .to_string(),
            );
        }
        let name = a["name"].as_str().unwrap_or("");
        if mode == "launch" {
            return self.launch(name, bg_launch);
        }
        let choices = unsafe { windows() };
        let target = if name.is_empty() && mode == "resize" {
            let h = unsafe { GetForegroundWindow() };
            choices
                .iter()
                .find(|w| w["hwnd"].as_u64() == Some(h as usize as u64))
        } else {
            choices
                .iter()
                .map(|w| (w, logic::fuzzy(name, w["title"].as_str().unwrap_or(""))))
                .filter(|(_, s)| *s >= 70.0)
                .reduce(|best, item| if item.1 > best.1 { item } else { best })
                .map(|(w, _)| w)
        }
        .ok_or_else(|| format!("Application {} not found.", titlecase(name)))?;
        let hwnd = target["hwnd"].as_u64().unwrap() as usize as HWND;
        let title = target["title"].as_str().unwrap_or("");
        if mode == "switch" {
            self.c.checkpoint()?;
            let minimized = unsafe { IsIconic(hwnd) != 0 };
            background::focus_verified(Some(&self.c), hwnd)?;
            return Ok(if minimized {
                format!(
                    "Restored {} from minimized and switched to it.",
                    titlecase(title)
                )
            } else {
                format!("Switched to {} window.", titlecase(title))
            });
        }
        if mode == "resize" {
            unsafe {
                if IsIconic(hwnd) != 0 {
                    return Ok(format!("{title} is minimized"));
                }
                if IsZoomed(hwnd) != 0 {
                    return Ok(format!("{title} is maximized"));
                }
            }
            let r = target["rect"].as_array().unwrap();
            let loc = if a["window_loc"].is_null() {
                [r[0].as_i64().unwrap() as i32, r[1].as_i64().unwrap() as i32]
            } else {
                point(&a["window_loc"])?
            };
            let size = if a["window_size"].is_null() {
                [
                    (r[2].as_i64().unwrap() - r[0].as_i64().unwrap()) as i32,
                    (r[3].as_i64().unwrap() - r[1].as_i64().unwrap()) as i32,
                ]
            } else {
                point(&a["window_size"])?
            };
            if size[0] <= 0 || size[1] <= 0 {
                return Err("window_size must be positive".into());
            }
            self.c.checkpoint()?;
            if unsafe {
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    loc[0],
                    loc[1],
                    size[0],
                    size[1],
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )
            } == 0
            {
                return Err("Window resize failed".into());
            }
            return Ok(format!(
                "{title} resized to {}x{} at {},{}.",
                size[0], size[1], loc[0], loc[1]
            ));
        }
        Err("Unsupported App mode".into())
    }

    fn launch(&self, name: &str, bg: bool) -> Result<String, String> {
        let output =
            powershell("@(Get-StartApps | Select-Object Name,AppID) | ConvertTo-Json -Compress")
                .unwrap_or_default();
        let apps: Value = serde_json::from_str(output.trim()).unwrap_or(json!([]));
        let mut apps = apps.as_array().cloned().unwrap_or_default();
        if apps.is_empty() {
            for root in [
                std::env::var_os("APPDATA")
                    .map(PathBuf::from)
                    .map(|p| p.join("Microsoft/Windows/Start Menu/Programs")),
                std::env::var_os("ProgramData")
                    .map(PathBuf::from)
                    .map(|p| p.join("Microsoft/Windows/Start Menu/Programs")),
            ]
            .into_iter()
            .flatten()
            {
                start_links(&root, &mut apps);
            }
        }
        if let Ok(localized)=powershell("@((New-Object -ComObject Shell.Application).NameSpace('shell:::{4234d49b-0245-4df3-b780-3893943456e1}').Items() | Select-Object Name,@{n='AppID';e={$_.Path}}) | ConvertTo-Json -Compress") {
            if let Ok(Value::Array(localized))=serde_json::from_str(&localized) {for app in localized {if !apps.iter().any(|a|a["Name"].as_str().unwrap_or("").eq_ignore_ascii_case(app["Name"].as_str().unwrap_or(""))) {apps.push(app);}}}
        }
        let matched = apps
            .iter()
            .map(|a| (a, logic::fuzzy(name, a["Name"].as_str().unwrap_or(""))))
            .filter(|(_, s)| *s >= 70.0)
            .reduce(|best, item| if item.1 > best.1 { item } else { best })
            .map(|(a, _)| a);
        let Some(app) = matched else {
            return Ok(format!("{} not found in start menu.", titlecase(name)));
        };
        let id = app["AppID"]
            .as_str()
            .ok_or("Invalid Start Menu identifier")?;
        let path = if std::path::Path::new(id).exists() {
            id.to_string()
        } else if id.contains('\\') {
            resolve_known_folder(id)?
        } else {
            format!("shell:AppsFolder\\{id}")
        };
        self.c.checkpoint()?;
        let win_style = if bg { " -WindowStyle Minimized" } else { "" };
        powershell_launch(&format!(
            "Start-Process -FilePath '{}'{win_style} -ErrorAction Stop",
            path.replace('\'', "''")
        ))?;
        for _ in 0..100 {
            self.c.checkpoint()?;
            if unsafe { windows() }.iter().any(|w| {
                w["title"]
                    .as_str()
                    .is_some_and(|s| logic::fuzzy(name, s) >= 70.0)
            }) {
                return Ok(format!("{} launched{}.", titlecase(name), if bg { " (background requested)" } else { "" }));
            }
            self.c.sleep(Duration::from_millis(100))?;
        }
        Ok(format!(
            "Launching {} sent, but window not detected yet.",
            titlecase(name)
        ))
    }
}

fn quote_win_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_owned();
    }
    let mut out = String::from("\"");
    let mut bs = 0;
    for ch in arg.chars() {
        if ch == '\\' {
            bs += 1;
        } else if ch == '"' {
            for _ in 0..bs * 2 + 1 {
                out.push('\\');
            }
            out.push('"');
            bs = 0;
        } else {
            for _ in 0..bs {
                out.push('\\');
            }
            bs = 0;
            out.push(ch);
        }
    }
    for _ in 0..bs * 2 {
        out.push('\\');
    }
    out.push('"');
    out
}

fn spawn_no_activate(exe: &str, args: &[String], cwd: Option<&str>) -> Result<u32, String> {
    let mut cmdline = quote_win_arg(exe);
    for a in args {
        cmdline.push(' ');
        cmdline.push_str(&quote_win_arg(a));
    }
    let mut cmd_w: Vec<u16> = cmdline.encode_utf16().chain(Some(0)).collect();
    let cwd_w: Option<Vec<u16>> = cwd.map(|d| d.encode_utf16().chain(Some(0)).collect());
    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    si.dwFlags = STARTF_USESHOWWINDOW;
    si.wShowWindow = SW_SHOWNOACTIVATE as u16;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        CreateProcessW(
            null_mut(),
            cmd_w.as_mut_ptr(),
            null_mut(),
            null_mut(),
            0,
            0x01000000, // CREATE_BREAKAWAY_FROM_JOB
            null_mut(),
            cwd_w.as_ref().map(|v| v.as_ptr()).unwrap_or(null_mut()),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(format!(
            "CreateProcessW(SW_SHOWNOACTIVATE) failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let pid = pi.dwProcessId;
    unsafe {
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
    }
    Ok(pid)
}

fn resolve_known_folder(id: &str) -> Result<String, String> {
    use std::os::windows::ffi::OsStringExt;
    if !id.starts_with('{') {
        return Ok(id.into());
    }
    let end = id
        .find('}')
        .ok_or("Invalid known-folder application path")?;
    let g = windows::core::GUID::try_from(&id[1..end]).map_err(|e| e.to_string())?;
    let guid = windows_sys::core::GUID {
        data1: g.data1,
        data2: g.data2,
        data3: g.data3,
        data4: g.data4,
    };
    unsafe {
        let mut path = null_mut();
        let hr =
            windows_sys::Win32::UI::Shell::SHGetKnownFolderPath(&guid, 0, null_mut(), &mut path);
        if hr < 0 || path.is_null() {
            return Err(format!(
                "Known-folder application path unavailable (0x{:08X})",
                hr as u32
            ));
        }
        let mut len = 0;
        while *path.add(len) != 0 {
            len += 1;
        }
        let folder = std::ffi::OsString::from_wide(std::slice::from_raw_parts(path, len));
        windows_sys::Win32::System::Com::CoTaskMemFree(path as *const _);
        Ok(PathBuf::from(folder)
            .join(id[end + 1..].trim_start_matches('\\'))
            .to_string_lossy()
            .into_owned())
    }
}

fn powershell(script: &str) -> Result<String, String> {
    powershell_flags(script, false)
}
fn powershell_launch(script: &str) -> Result<String, String> {
    powershell_flags(script, true)
}
fn powershell_flags(script: &str, user_launch: bool) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    let script = format!("$ErrorActionPreference='Stop';[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false);{script}");
    let out = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(0x08000000 | if user_launch { 0x01000000 } else { 0 })
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!(
            "PowerShell failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn start_links(dir: &std::path::Path, out: &mut Vec<Value>) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                start_links(&p, out);
            } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("lnk")) {
                if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                    out.push(json!({"Name":stem,"AppID":p.to_string_lossy()}));
                }
            }
        }
    }
}

pub unsafe fn window_info(hwnd: HWND) -> Result<Value, String> {
    if IsWindow(hwnd) == 0 {
        return Err("STALE_HWND".into());
    }
    let mut r: RECT = std::mem::zeroed();
    if GetWindowRect(hwnd, &mut r) == 0 {
        return Err("GetWindowRect failed".into());
    }
    let mut pid = 0u32;
    let tid = GetWindowThreadProcessId(hwnd, &mut pid);
    Ok(json!({
        "hwnd": hwnd as usize,
        "processId": pid,
        "threadId": tid,
        "title": background::hwnd_title(hwnd),
        "rect": [r.left, r.top, r.right, r.bottom],
        "visible": IsWindowVisible(hwnd) != 0,
        "minimized": IsIconic(hwnd) != 0,
        "captureMode": "window-capture; occluded pixels captured via WGC/PrintWindow",
    }))
}

pub unsafe fn windows() -> Vec<Value> {
    unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if IsWindowVisible(hwnd) != 0 {
            let out = &mut *(lparam as *mut Vec<Value>);
            if let Ok(info) = window_info(hwnd) {
                out.push(info);
            }
        }
        1
    }
    let mut out = vec![];
    EnumWindows(Some(collect), &mut out as *mut _ as isize);
    out
}
