// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.
// Adapted for Maxa Device (Apache-2.0) from trycua/cua libs/cua-driver
// cua-driver-core/src/recording/{mod,state,tools,redact}.rs @ ad1db71136ee4dcdf7e3e1b9b1ba4393582befe5.

use super::{
    capture,
    control::Coordinator,
    cua_compat::{
        strip_verbatim_prefix, Redactions, RECORDING_MAX_BYTES, RECORDING_MAX_SECS,
        RECORDING_MAX_STEPS,
    },
    input,
};
use serde_json::{json, Value};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn find_ffmpeg() -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join("ffmpeg.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
        let candidate_plain = dir.join("ffmpeg");
        if candidate_plain.is_file() {
            return Some(candidate_plain);
        }
    }
    None
}

fn dir_size(path: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                total = total.saturating_add(dir_size(&p));
            } else if let Ok(meta) = p.metadata() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

fn clean_path_str(p: &Path) -> String {
    strip_verbatim_prefix(&p.to_string_lossy())
}

pub struct RecordingSession {
    pub owner: String,
    pub output_dir: PathBuf,
    pub is_private_stage: bool,
    pub include_ui_tree: bool,
    pub started_at: Instant,
    pub next_turn: u32,
    pub bytes_written: u64,
    pub video_active: bool,
    pub video_error: Option<String>,
    pub video_path: Option<PathBuf>,
    pub last_stopped_reason: Option<String>,
    redactions: Redactions,
    ffmpeg: Option<Child>,
    cursor_stop: Arc<AtomicBool>,
    cursor_thread: Option<std::thread::JoinHandle<()>>,
}

impl RecordingSession {
    pub fn start(
        owner: String,
        output_dir: PathBuf,
        is_private_stage: bool,
        record_video: bool,
        include_ui_tree: bool,
        redact_values: Vec<String>,
    ) -> Result<Self, String> {
        let redactions = Redactions::new(redact_values)?;
        fs::create_dir_all(&output_dir).map_err(|e| format!("create output_dir failed: {e}"))?;
        let canonical = fs::canonicalize(&output_dir).unwrap_or_else(|_| output_dir.clone());
        let output_dir = PathBuf::from(clean_path_str(&canonical));
        let started_unix_ms = unix_ms();

        // Write session.json WITHOUT redact_values (in-memory only!).
        let mut video_active = false;
        let video_error = None;
        let mut video_path = None;
        let mut ffmpeg_child = None;

        if record_video {
            if let Err(e) = super::desktop::current() {
                return Err(format!("Cannot start video recording: {e}"));
            }
            let Some(ffmpeg_exe) = find_ffmpeg() else {
                return Err("ffmpeg executable not found on host PATH; retry with record_video=false or install ffmpeg".into());
            };
            let mp4 = output_dir.join("recording.mp4");
            let mut cmd = Command::new(ffmpeg_exe);
            cmd.creation_flags(CREATE_NO_WINDOW)
                .args([
                    "-y",
                    "-f",
                    "gdigrab",
                    "-framerate",
                    "30",
                    "-i",
                    "desktop",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-pix_fmt",
                    "yuv420p",
                    "-movflags",
                    "+faststart",
                ])
                .arg(&mp4)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            match cmd.spawn() {
                Ok(child) => {
                    video_active = true;
                    video_path = Some(mp4);
                    ffmpeg_child = Some(child);
                }
                Err(e) => {
                    return Err(format!("failed to launch ffmpeg: {e}"));
                }
            }
        }

        let cursor_stop = Arc::new(AtomicBool::new(false));
        let cursor_path = output_dir.join("cursor.jsonl");
        let cursor_thread = if record_video {
            let stop_flag = cursor_stop.clone();
            let started = Instant::now();
            let cp = cursor_path.clone();
            Some(std::thread::spawn(move || {
                let Ok(mut f) = OpenOptions::new().create(true).append(true).open(cp) else {
                    return;
                };
                while !stop_flag.load(Ordering::SeqCst) {
                    if let Ok([x, y]) = input::cursor() {
                        let line = json!({
                            "t_ms": started.elapsed().as_millis() as u64,
                            "x": x,
                            "y": y,
                        });
                        let _ = writeln!(f, "{line}");
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }))
        } else {
            None
        };

        let session_meta = json!({
            "schema_version": 1,
            "started_at_unix_ms": started_unix_ms,
            "record_video": record_video,
            "include_ui_tree": include_ui_tree,
            "redaction_enabled": !redactions.is_empty(),
            "quotas": {
                "max_seconds": RECORDING_MAX_SECS,
                "max_steps": RECORDING_MAX_STEPS,
                "max_bytes": RECORDING_MAX_BYTES,
            },
            "note": "redact_values are held in memory only and never persisted; screenshots/video are not masked."
        });
        let session_bytes = serde_json::to_vec_pretty(&session_meta).unwrap_or_default();
        fs::write(output_dir.join("session.json"), &session_bytes)
            .map_err(|e| format!("write session.json failed: {e}"))?;

        Ok(Self {
            owner,
            output_dir,
            is_private_stage,
            include_ui_tree,
            started_at: Instant::now(),
            next_turn: 1,
            bytes_written: session_bytes.len() as u64,
            video_active,
            video_error,
            video_path,
            last_stopped_reason: None,
            redactions,
            ffmpeg: ffmpeg_child,
            cursor_stop,
            cursor_thread,
        })
    }

    pub fn quota_hit(&self) -> bool {
        self.started_at.elapsed().as_secs() >= RECORDING_MAX_SECS
            || (self.next_turn.saturating_sub(1) as usize) >= RECORDING_MAX_STEPS
            || self.bytes_written >= RECORDING_MAX_BYTES
    }

    pub fn status_json(&self) -> Value {
        json!({
            "recording": true,
            "owner": self.owner,
            "output_dir": clean_path_str(&self.output_dir),
            "session_path": clean_path_str(&self.output_dir.join("session.json")),
            "video_active": self.video_active,
            "video_path": self.video_path.as_ref().map(|p| clean_path_str(p)),
            "video_error": self.video_error,
            "elapsed_seconds": self.started_at.elapsed().as_secs(),
            "turns": self.next_turn.saturating_sub(1),
            "bytes_written": self.bytes_written,
            "stopped_reason": self.last_stopped_reason,
            "private_stage": self.is_private_stage,
        })
    }

    pub fn begin_turn(
        &mut self,
        c: &Coordinator,
        hwnd: Option<usize>,
        point: Option<[i32; 2]>,
    ) -> Option<PendingTurn> {
        if self.quota_hit() {
            return None;
        }
        // Check if desktop stopped being capturable mid-session; retain static turns.
        if self.video_active && super::desktop::current().is_err() {
            self.stop_ffmpeg();
            self.video_active = false;
            self.video_error = Some("interactive desktop became unavailable during recording".into());
        }
        let turn_num = self.next_turn;
        let turn_dir = self.output_dir.join(format!("turn-{turn_num:05}"));
        if fs::create_dir_all(&turn_dir).is_err() {
            return None;
        }
        let before = if let Some(h) = hwnd {
            capture::capture_raw_window(c, h as windows_sys::Win32::Foundation::HWND).ok()
        } else {
            capture::displays()
                .ok()
                .and_then(|ds| {
                    let full = capture::Rect {
                        left: ds.iter().map(|d| d.rect.left).min()?,
                        top: ds.iter().map(|d| d.rect.top).min()?,
                        right: ds.iter().map(|d| d.rect.right).max()?,
                        bottom: ds.iter().map(|d| d.rect.bottom).max()?,
                    };
                    capture::capture_raw_rect(c, full).ok().map(|img| (img, full))
                })
        };
        let mut before_status = "unavailable";
        let mut click_status = "not_applicable";
        if let Some((ref img, rect)) = before {
            let mut png = std::io::Cursor::new(Vec::new());
            if img.write_to(&mut png, image::ImageFormat::Png).is_ok() {
                let b = png.into_inner();
                if fs::write(turn_dir.join("before.png"), &b).is_ok() {
                    self.bytes_written = self.bytes_written.saturating_add(b.len() as u64);
                    before_status = "captured";
                }
            }
            if let Some(p) = point {
                let rel = [p[0] - rect.left, p[1] - rect.top];
                if let Ok(marked) = capture::render_click_marker(img, rel) {
                    if fs::write(turn_dir.join("click.png"), &marked).is_ok() {
                        self.bytes_written = self.bytes_written.saturating_add(marked.len() as u64);
                        click_status = "captured";
                    }
                }
            }
        }
        Some(PendingTurn {
            turn_dir,
            hwnd,
            before_status,
            click_status,
            started_ms: self.started_at.elapsed().as_millis() as u64,
        })
    }

    pub fn finish_turn(
        &mut self,
        c: &Coordinator,
        turn: PendingTurn,
        tool: &str,
        args: &Value,
        delivery_used: &str,
        effect: &str,
        summary: &str,
        point: Option<[i32; 2]>,
        preflight_refused: bool,
        ui_tree_note: Option<(&'static str, String)>,
    ) {
        let after = if preflight_refused {
            None
        } else if let Some(h) = turn.hwnd {
            capture::capture_raw_window(c, h as windows_sys::Win32::Foundation::HWND)
                .ok()
                .map(|(img, _)| img)
        } else {
            capture::displays().ok().and_then(|ds| {
                let full = capture::Rect {
                    left: ds.iter().map(|d| d.rect.left).min()?,
                    top: ds.iter().map(|d| d.rect.top).min()?,
                    right: ds.iter().map(|d| d.rect.right).max()?,
                    bottom: ds.iter().map(|d| d.rect.bottom).max()?,
                };
                capture::capture_raw_rect(c, full).ok()
            })
        };
        let mut after_status = if preflight_refused {
            "action_refused_before_dispatch"
        } else {
            "unavailable"
        };
        if let Some(img) = after {
            let mut png = std::io::Cursor::new(Vec::new());
            if img.write_to(&mut png, image::ImageFormat::Png).is_ok() {
                let b = png.into_inner();
                if fs::write(turn.turn_dir.join("after.png"), &b).is_ok() {
                    self.bytes_written = self.bytes_written.saturating_add(b.len() as u64);
                    after_status = "captured";
                }
            }
        }
        let mut action_json = json!({
            "tool": tool,
            "arguments": args,
            "delivery_used": delivery_used,
            "effect": effect,
            "hwnd": turn.hwnd,
            "point": point,
            "summary": summary,
            "t_start_ms": turn.started_ms,
            "t_end_ms": self.started_at.elapsed().as_millis() as u64,
            "timestamp_unix_ms": unix_ms(),
        });
        let redacted = self.redactions.scrub_json(&mut action_json);
        action_json["redacted"] = json!(redacted);
        let action_bytes = serde_json::to_vec_pretty(&action_json).unwrap_or_default();
        if fs::write(turn.turn_dir.join("action.json"), &action_bytes).is_ok() {
            self.bytes_written = self.bytes_written.saturating_add(action_bytes.len() as u64);
        }

        let (tree_status, tree_detail) = match ui_tree_note {
            Some((st, d)) => (st, Some(d)),
            None if !self.include_ui_tree => ("state_capture_disabled", None),
            None => ("not_collected", None),
        };
        let mut evidence = json!({
            "schema": "maxa-turn-evidence/v1",
            "before": {"screenshot": {"status": turn.before_status}},
            "after": {"screenshot": {"status": after_status}},
            "click": {"status": turn.click_status},
            "state": {"status": tree_status, "detail": tree_detail},
        });
        self.redactions.scrub_json(&mut evidence);
        let ev_bytes = serde_json::to_vec_pretty(&evidence).unwrap_or_default();
        if fs::write(turn.turn_dir.join("evidence.json"), &ev_bytes).is_ok() {
            self.bytes_written = self.bytes_written.saturating_add(ev_bytes.len() as u64);
        }
        self.next_turn = self.next_turn.saturating_add(1);
    }

    pub fn record_preflight_refusal(
        &mut self,
        tool: &str,
        args: &Value,
        reason: &str,
    ) {
        if self.quota_hit() {
            return;
        }
        let turn_num = self.next_turn;
        let turn_dir = self.output_dir.join(format!("turn-{turn_num:05}"));
        if fs::create_dir_all(&turn_dir).is_err() {
            return;
        }
        let mut action_json = json!({
            "tool": tool,
            "arguments": args,
            "delivery_used": "none",
            "effect": "refused",
            "summary": reason,
            "classification": "action_refused_before_dispatch",
            "timestamp_unix_ms": unix_ms(),
        });
        let redacted = self.redactions.scrub_json(&mut action_json);
        action_json["redacted"] = json!(redacted);
        let bytes = serde_json::to_vec_pretty(&action_json).unwrap_or_default();
        if fs::write(turn_dir.join("action.json"), &bytes).is_ok() {
            self.bytes_written = self.bytes_written.saturating_add(bytes.len() as u64);
        }
        self.next_turn = self.next_turn.saturating_add(1);
    }

    fn stop_ffmpeg(&mut self) {
        if let Some(mut child) = self.ffmpeg.take() {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(b"q\n");
                let _ = stdin.flush();
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    pub fn stop(mut self, reason: &str) -> Value {
        self.cursor_stop.store(true, Ordering::SeqCst);
        self.stop_ffmpeg();
        if let Some(h) = self.cursor_thread.take() {
            let _ = h.join();
        }
        self.redactions.clear();
        self.video_active = false;
        self.last_stopped_reason = Some(reason.into());
        let total_bytes = dir_size(&self.output_dir);
        let video_exists = self.video_path.as_ref().is_some_and(|p| p.is_file());
        json!({
            "recording": false,
            "owner": self.owner,
            "output_dir": clean_path_str(&self.output_dir),
            "session_path": clean_path_str(&self.output_dir.join("session.json")),
            "video_active": false,
            "video_path": self.video_path.as_ref().filter(|_| video_exists).map(|p| clean_path_str(p)),
            "video_error": self.video_error,
            "elapsed_seconds": self.started_at.elapsed().as_secs(),
            "turns": self.next_turn.saturating_sub(1),
            "bytes_written": total_bytes,
            "stopped_reason": reason,
            "private_stage": self.is_private_stage,
        })
    }
}

impl Drop for RecordingSession {
    fn drop(&mut self) {
        self.cursor_stop.store(true, Ordering::SeqCst);
        self.stop_ffmpeg();
        if let Some(h) = self.cursor_thread.take() {
            let _ = h.join();
        }
        self.redactions.clear();
    }
}

pub struct PendingTurn {
    pub turn_dir: PathBuf,
    pub hwnd: Option<usize>,
    pub before_status: &'static str,
    pub click_status: &'static str,
    pub started_ms: u64,
}
