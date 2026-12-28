//! Snapshot/Screenshot orchestration (full desktop visible-crop + single-window
//! non-activated WGC/PrintWindow capture + Chromium UIA warmup) and MCP content.
use super::{
    background, capture,
    cua_compat::is_chromium_window_class,
    input,
    labels::CaptureMeta,
    tools::{boolean, windows, Backend},
    tree::Tree,
    virtual_desktop,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HWND as ComHwnd;
use windows_sys::Win32::{Foundation::*, System::Threading::*, UI::WindowsAndMessaging::*};

impl Backend {
    pub(super) fn observe(&mut self, tool: &str, a: &Value) -> Result<Value, String> {
        let _ = super::dpi::use_per_monitor_v2_for_current_thread();
        let screenshot = tool == "Screenshot";
        let ui_tree = !screenshot && boolean(a, "use_ui_tree", true)?;
        let dom = !screenshot && boolean(a, "use_dom", false)?;
        if dom && !ui_tree {
            return Err("use_dom=True requires use_ui_tree=True".into());
        }
        let has_display = !a["display"].is_null();
        let target_hwnd = if !a["hwnd"].is_null() {
            if has_display {
                return Err("hwnd and display are mutually exclusive".into());
            }
            let raw = a["hwnd"]
                .as_u64()
                .ok_or("hwnd must be a positive integer")?;
            let h = background::validate_target_hwnd(raw)?;
            if unsafe { IsIconic(h) } != 0 {
                return Err("WINDOW_MINIMIZED: target window is minimized; restore it before capturing".into());
            }
            Some(h)
        } else {
            None
        };
        let saved = a["save_path"].as_str().filter(|s| !s.is_empty());
        let vision = screenshot || boolean(a, "use_vision", false)? || saved.is_some();
        let annotation = boolean(a, "use_annotation", !screenshot)?;
        let displays = capture::displays()?;
        let region_opt = if !a["region"].is_null() {
            let g = capture::geometry(&json!({"region": a["region"]}), &displays)?;
            Some(g.rect)
        } else {
            None
        };
        let geometry = if let Some(h) = target_hwnd {
            let mut wr: RECT = unsafe { std::mem::zeroed() };
            if unsafe { GetWindowRect(h, &mut wr) } == 0 {
                return Err("GetWindowRect failed for target hwnd".into());
            }
            let base = capture::Rect::from(wr);
            let rect = if let Some(reg) = region_opt {
                reg.intersect(base)
                    .ok_or("region does not overlap target hwnd bounds")?
            } else {
                base
            };
            capture::Geometry {
                rect,
                selected: vec![],
                filtered: region_opt.is_some(),
            }
        } else {
            capture::geometry(a, &displays)?
        };
        let rect = geometry.rect;
        let mut tree = Tree::default();
        tree.allow_occluded = target_hwnd.is_some();
        let mut provenance = vec![];
        let mut listed = vec![];
        let foreground = unsafe { GetForegroundWindow() };
        if !screenshot {
            self.labels.clear();
        }
        let mut chromium_note: Option<String> = None;
        if ui_tree {
            listed = unsafe { windows() }
                .into_iter()
                .filter(|w| {
                    let hwnd = w["hwnd"].as_u64().unwrap_or(0) as usize as HWND;
                    class(hwnd) != "MaxaAIControlIndicator" && super::visibility::window(hwnd)
                })
                .collect();
            let uia = self
                .uia
                .as_ref()
                .ok_or("UI Automation is unavailable on this interactive desktop")?;
            let walk_hwnds: Vec<(HWND, String, u32, capture::Rect)> = if let Some(h) = target_hwnd {
                let mut pid = 0u32;
                unsafe { GetWindowThreadProcessId(h, &mut pid) };
                vec![(h, background::hwnd_title(h), pid, rect)]
            } else {
                if geometry.filtered {
                    listed.retain(|w| window_rect(w).is_some_and(|r| r.intersect(rect).is_some()));
                }
                let mut walk: Vec<_> = listed
                    .iter()
                    .filter(|w| {
                        let hwnd = w["hwnd"].as_u64().unwrap_or(0) as usize as HWND;
                        let cls = class(hwnd);
                        geometry.filtered
                            || hwnd == foreground
                            || cls == "Shell_TrayWnd"
                            || cls == "Shell_SecondaryTrayWnd"
                            || cls == "Progman"
                            || unsafe { GetWindow(hwnd, GW_OWNER) } == foreground
                    })
                    .collect();
                walk.sort_by_key(|w| w["hwnd"].as_u64() != Some(foreground as usize as u64));
                walk.into_iter()
                    .filter_map(|w| {
                        let h = w["hwnd"].as_u64().unwrap_or(0) as usize as HWND;
                        let clip = window_rect(w).and_then(|r| r.intersect(rect))?;
                        Some((
                            h,
                            w["title"].as_str().unwrap_or("").to_string(),
                            w["processId"].as_u64().unwrap_or(0) as u32,
                            clip,
                        ))
                    })
                    .collect()
            };
            for (hwnd, name, pid, clip) in walk_hwnds {
                self.c.checkpoint()?;
                let exe = process_name(pid);
                let cls = class(hwnd);
                let browser = matches!(exe.as_str(), "chrome.exe" | "msedge.exe" | "firefox.exe")
                    || is_chromium_window_class(&cls);
                let first = tree.elements.len();
                unsafe {
                    tree.window(
                        uia,
                        &self.c,
                        ComHwnd(hwnd),
                        &name,
                        browser,
                        exe == "firefox.exe",
                        dom,
                        clip,
                    )?;
                }
                // Bounded <=1500ms Chromium UIA lazy-activation warmup retry.
                if is_chromium_window_class(&cls)
                    && (dom || target_hwnd.is_some())
                    && tree.elements[first..].iter().filter(|e| e.interactive).count() <= 1
                {
                    let deadline = Instant::now() + Duration::from_millis(1500);
                    let mut retry_count = 0;
                    while Instant::now() < deadline {
                        self.c.sleep(Duration::from_millis(200))?;
                        let mut attempt = Tree::default();
                        attempt.allow_occluded = target_hwnd.is_some();
                        unsafe {
                            let _ = attempt.window(
                                uia,
                                &self.c,
                                ComHwnd(hwnd),
                                &name,
                                browser,
                                false,
                                dom,
                                clip,
                            );
                        }
                        retry_count += 1;
                        if attempt.elements.iter().filter(|e| e.interactive).count() > 1 {
                            tree.elements.truncate(first);
                            tree.elements.extend(attempt.elements);
                            tree.notes.extend(attempt.notes);
                            tree.truncated |= attempt.truncated;
                            break;
                        }
                    }
                    if tree.elements[first..].iter().filter(|e| e.interactive).count() <= 1 {
                        chromium_note = Some(format!(
                            "Chromium UIA subtree still minimal after {retry_count} warmup retries (<=1500ms); retry Snapshot if the page just loaded."
                        ));
                    }
                }
                let mut wr: RECT = unsafe { std::mem::zeroed() };
                if unsafe { GetWindowRect(hwnd, &mut wr) } != 0 {
                    provenance.push((first..tree.elements.len(), hwnd, capture::Rect::from(wr), pid));
                }
            }
        }
        tree.assign_labels();
        let mut points = std::collections::HashMap::new();
        for (range, hwnd, r, process) in provenance {
            for e in &tree.elements[range] {
                let (Some(label), Some(bounds)) = (e.label, e.bounds) else {
                    continue;
                };
                let point = bounds.center();
                let hit = unsafe {
                    WindowFromPoint(POINT {
                        x: point[0],
                        y: point[1],
                    })
                };
                let child = if unsafe { GetAncestor(hit, GA_ROOT) } == hwnd && hit != hwnd {
                    hit
                } else {
                    std::ptr::null_mut()
                };
                let mut child_rect: RECT = unsafe { std::mem::zeroed() };
                let child_rect =
                    if !child.is_null() && unsafe { GetWindowRect(child, &mut child_rect) } != 0 {
                        Some([
                            child_rect.left,
                            child_rect.top,
                            child_rect.right,
                            child_rect.bottom,
                        ])
                    } else {
                        None
                    };
                points.insert(
                    label,
                    super::labels::Label {
                        point,
                        window: hwnd as usize,
                        process,
                        window_rect: [r.left, r.top, r.right, r.bottom],
                        bounds: [bounds.left, bounds.top, bounds.right, bounds.bottom],
                        child: child as usize,
                        child_rect,
                        element: e.element.clone(),
                        element_rect: e.source_bounds.map(|r| [r.left, r.top, r.right, r.bottom]),
                        allow_occluded: target_hwnd.is_some(),
                    },
                );
            }
        }
        let cursor = input::cursor().ok().filter(|p| rect.contains(*p));
        let grid = match (
            a["width_reference_line"].as_i64(),
            a["height_reference_line"].as_i64(),
        ) {
            (Some(w), Some(h)) if w > 0 && h > 0 => {
                Some([w.min(u32::MAX as i64) as u32, h.min(u32::MAX as i64) as u32])
            }
            _ => None,
        };
        let mut capture_backend = "native-gdi";
        let mut capture_rect = rect;
        let image = if vision {
            if let Some(h) = target_hwnd {
                let (img, r, backend_name) = capture::capture_window(
                    &self.c,
                    h,
                    region_opt,
                    &tree,
                    annotation,
                    grid,
                    cursor,
                    &mut self.black_hints,
                )?;
                capture_backend = backend_name;
                capture_rect = r;
                Some(img)
            } else {
                Some(capture::capture(
                    &self.c, rect, &tree, annotation, grid, cursor,
                )?)
            }
        } else {
            None
        };
        let saved = match (saved, image.as_ref()) {
            (Some(path), Some(image)) => Some(capture::save(&image.bytes, path)?),
            _ => None,
        };
        self.c.checkpoint()?;
        let snapshot_id = if !screenshot {
            let sid = self.labels.next_snapshot_id();
            self.labels.replace_with_id(sid.clone(), points);
            sid
        } else {
            self.labels.current_snapshot_id().unwrap_or("none").to_string()
        };
        if let Some(img) = image.as_ref() {
            self.labels.set_last_capture(CaptureMeta {
                rect: [
                    capture_rect.left,
                    capture_rect.top,
                    capture_rect.right,
                    capture_rect.bottom,
                ],
                delivered: [img.width, img.height],
                hwnd: target_hwnd.map(|h| h as usize),
            });
        }
        let cursor_text = cursor
            .map(|p| format!("({}, {})", p[0], p[1]))
            .unwrap_or("None".into());
        let mut metadata = format!("Cursor Position: {cursor_text}\nSnapshot ID: {snapshot_id}\n");
        if let Some(h) = target_hwnd {
            metadata.push_str(&format!("Target HWND: {}\n", h as usize));
        }
        if let Some(image) = image.as_ref() {
            let mode_label = if target_hwnd.is_some() {
                "window-capture"
            } else {
                "visible-crop"
            };
            metadata.push_str(&format!(
                "Capture Mode: {mode_label}\nCapture Rect: ({},{},{},{})\nOriginal Image Size: ({},{})\nReturned Image Size: ({},{})\nCoordinate Mapping: x={}+image_x*{}/{}; y={}+image_y*{}/{}; round independently\n",
                capture_rect.left,
                capture_rect.top,
                capture_rect.width(),
                capture_rect.height(),
                capture_rect.width(),
                capture_rect.height(),
                image.width,
                image.height,
                capture_rect.left,
                capture_rect.width(),
                image.width,
                capture_rect.top,
                capture_rect.height(),
                image.height
            ));
        }
        metadata.push_str("Visible Displays: ");
        metadata.push_str(
            &displays
                .iter()
                .map(|d| {
                    format!(
                        "{}:{} {}{}",
                        d.index,
                        d.name,
                        d.rect.xyxy(),
                        if d.primary { " primary" } else { "" }
                    )
                })
                .collect::<Vec<_>>()
                .join("; "),
        );
        metadata.push('\n');
        if !geometry.selected.is_empty() {
            metadata.push_str(&format!(
                "Selected Displays: {}\n",
                geometry
                    .selected
                    .iter()
                    .map(|n| n.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            ));
        }
        if geometry.filtered {
            metadata.push_str(&format!(
                "Screenshot Region: {}\nCoordinate Space: Virtual desktop coordinates\n",
                capture_rect.xyxy()
            ));
            if ui_tree && target_hwnd.is_none() {
                metadata.push_str("UI Tree Scope: Region-filtered. Windows and UI elements outside this region are omitted. Omit region and display to inspect the full desktop.\n");
            }
        }
        if image.is_some() {
            metadata.push_str(&format!("Screenshot Backend: {capture_backend}\n"));
        }
        if let Some(note) = chromium_note {
            metadata.push_str(&format!("Notice: {note}\n"));
        }
        if let Some(path) = saved {
            metadata.push_str(&format!("Screenshot Saved To: {path}\n"));
        }
        let (desktop, desktops) = match virtual_desktop::execute("desktops", None, None) {
            Ok(v) => {
                let all = v["desktops"].as_array().cloned().unwrap_or_default();
                let current = all
                    .iter()
                    .find(|d| d["id"] == v["currentId"])
                    .map(|d| d["name"].as_str().unwrap_or(""))
                    .unwrap_or("Unknown")
                    .to_string();
                (
                    name_table(&[current]),
                    name_table(
                        &all.iter()
                            .map(|d| d["name"].as_str().unwrap_or("").to_string())
                            .collect::<Vec<_>>(),
                    ),
                )
            }
            Err(e) => (format!("Unavailable: {e}"), format!("Unavailable: {e}")),
        };
        let (active, opened) = if ui_tree {
            let current = listed
                .iter()
                .find(|w| w["hwnd"].as_u64() == Some(foreground as usize as u64));
            let active = current
                .map(|w| window_table(&[w]))
                .unwrap_or("No active window found".into());
            let rest = listed
                .iter()
                .filter(|w| w["hwnd"].as_u64() != Some(foreground as usize as u64))
                .collect::<Vec<_>>();
            (
                active,
                if rest.is_empty() {
                    "No windows found".into()
                } else {
                    window_table(&rest)
                },
            )
        } else {
            let note =
                "Not listed: Screenshot skips window enumeration. Call Snapshot for windows.";
            (note.into(), note.into())
        };
        if screenshot {
            metadata.push_str("UI Tree: Skipped for fast screenshot-only capture. Call Snapshot when you need interactive or scrollable elements.\n");
        }
        let mut text = format!(
            "{metadata}\nActive Desktop:\n{desktop}\n\nAll Desktops:\n{desktops}\n\nFocused Window:\n{active}\n\nOpened Windows:\n{opened}"
        );
        if !screenshot {
            text.push_str(&format!(
                "\n\nUI Tree:\n{}",
                if ui_tree {
                    tree.render()
                } else {
                    "No elements".into()
                }
            ));
            if ui_tree {
                text.push_str("\nLabels refer only to this successful Snapshot and snapshot_id; label coordinates are physical virtual-desktop pixels, not returned-image pixels.");
            }
        }
        let mut content = vec![json!({"type":"text","text":text})];
        if let Some(image) = image {
            content.push(
                json!({"type":"image","mimeType":"image/png","data":STANDARD.encode(image.bytes)}),
            );
        }
        Ok(json!({"content":content}))
    }
}

fn window_rect(w: &Value) -> Option<capture::Rect> {
    let a = w["rect"].as_array()?;
    Some(capture::Rect {
        left: a.first()?.as_i64()? as i32,
        top: a.get(1)?.as_i64()? as i32,
        right: a.get(2)?.as_i64()? as i32,
        bottom: a.get(3)?.as_i64()? as i32,
    })
}
fn class(hwnd: HWND) -> String {
    background::hwnd_class(hwnd)
}
fn process_name(pid: u32) -> String {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return String::new();
        }
        let mut buffer = [0u16; 32768];
        let mut len = buffer.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut len);
        CloseHandle(handle);
        if ok == 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buffer[..len as usize])
            .rsplit('\\')
            .next()
            .unwrap_or("")
            .to_lowercase()
    }
}
fn name_table(names: &[String]) -> String {
    format!("Name\n--------------------\n{}", names.join("\n"))
}
fn window_table(windows: &[&Value]) -> String {
    let mut out = vec![
        "Name | Depth | Status | Width | Height | Handle".into(),
        "-----|-------|--------|-------|--------|-------".into(),
    ];
    for (depth, w) in windows.iter().enumerate() {
        let r = window_rect(w);
        out.push(format!(
            "{} | {} | {} | {} | {} | {}",
            super::tree::clean(w["title"].as_str().unwrap_or("")),
            depth,
            if w["minimized"] == true {
                "Minimized"
            } else if unsafe { IsZoomed(w["hwnd"].as_u64().unwrap_or(0) as usize as HWND) } != 0 {
                "Maximized"
            } else {
                "Normal"
            },
            r.map(|r| r.width()).unwrap_or(0),
            r.map(|r| r.height()).unwrap_or(0),
            w["hwnd"]
        ));
    }
    out.join("\n")
}
