//! Successful Snapshot provenance, monotonic snapshot_id, and capture geometry,
//! isolated per worker and caller.
use std::collections::HashMap;

#[derive(Clone)]
pub struct Label {
    pub point: [i32; 2],
    pub window: usize,
    pub process: u32,
    pub window_rect: [i32; 4],
    pub bounds: [i32; 4],
    pub child: usize,
    pub child_rect: Option<[i32; 4]>,
    #[cfg(windows)]
    pub element: Option<windows::Win32::UI::Accessibility::IUIAutomationElement>,
    pub element_rect: Option<[i32; 4]>,
    pub allow_occluded: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct CaptureMeta {
    pub rect: [i32; 4],
    pub delivered: [u32; 2],
    pub hwnd: Option<usize>,
}

/// Pure freshness decision; OS/UIA collection remains at the Windows boundary.
pub fn fresh(
    label: &Label,
    window_rect: Option<[i32; 4]>,
    hit_window: usize,
    element_unchanged: bool,
) -> bool {
    window_rect == Some(label.window_rect)
        && (label.allow_occluded || hit_window == label.window)
        && label.bounds[0] <= label.point[0]
        && label.point[0] < label.bounds[2]
        && label.bounds[1] <= label.point[1]
        && label.point[1] < label.bounds[3]
        && element_unchanged
}

#[derive(Default)]
struct OwnerState {
    snapshot_id: Option<String>,
    points: Option<HashMap<i64, Label>>,
    last_capture: Option<CaptureMeta>,
}

#[derive(Default)]
pub struct Labels {
    owner: String,
    next_seq: u64,
    owners: HashMap<String, OwnerState>,
}

impl Labels {
    pub fn select_owner(&mut self, owner: &str) {
        if self.owner != owner {
            self.owner = owner.into();
        }
    }

    fn current(&self) -> Option<&OwnerState> {
        self.owners.get(&self.owner)
    }

    fn current_mut(&mut self) -> &mut OwnerState {
        self.owners.entry(self.owner.clone()).or_default()
    }

    pub fn clear(&mut self) {
        if let Some(st) = self.owners.get_mut(&self.owner) {
            st.points = None;
            st.snapshot_id = None;
        }
    }

    pub fn next_snapshot_id(&mut self) -> String {
        self.next_seq = self.next_seq.saturating_add(1);
        format!("s{}", self.next_seq)
    }

    pub fn replace_with_id(&mut self, snapshot_id: String, points: HashMap<i64, Label>) {
        let st = self.current_mut();
        st.snapshot_id = Some(snapshot_id);
        st.points = Some(points);
    }

    #[allow(dead_code)]
    pub fn replace(&mut self, points: HashMap<i64, Label>) {
        let id = self.next_snapshot_id();
        self.replace_with_id(id, points);
    }

    pub fn set_last_capture(&mut self, meta: CaptureMeta) {
        self.current_mut().last_capture = Some(meta);
    }

    pub fn last_capture(&self) -> Option<CaptureMeta> {
        self.current().and_then(|s| s.last_capture)
    }

    pub fn current_snapshot_id(&self) -> Option<&str> {
        self.current().and_then(|s| s.snapshot_id.as_deref())
    }

    pub fn verify_snapshot_id(&self, expected: Option<&str>) -> Result<(), String> {
        let Some(expected) = expected.filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        let actual = self.current_snapshot_id();
        if actual == Some(expected) {
            Ok(())
        } else {
            Err(format!(
                "STALE_REVISION: expected snapshot_id '{expected}', current is '{}'; call Snapshot again before acting.",
                actual.unwrap_or("none")
            ))
        }
    }

    pub fn get(&self, label: i64) -> Result<&Label, String> {
        self.current()
            .and_then(|s| s.points.as_ref())
            .ok_or("Desktop state is empty. Please call Snapshot first.")?
            .get(&label)
            .ok_or_else(|| {
                format!("Failed to find element with label {label}; take a Snapshot first.")
            })
    }

    #[cfg(windows)]
    pub fn resolve(&self, label: i64) -> Result<[i32; 2], String> {
        use windows_sys::Win32::{Foundation::*, UI::WindowsAndMessaging::*};
        unsafe fn rect(hwnd: HWND) -> Option<[i32; 4]> {
            let mut r: RECT = std::mem::zeroed();
            if IsWindow(hwnd) == 0
                || IsWindowVisible(hwnd) == 0
                || IsIconic(hwnd) != 0
                || GetWindowRect(hwnd, &mut r) == 0
            {
                None
            } else {
                Some([r.left, r.top, r.right, r.bottom])
            }
        }
        let target = self.get(label)?;
        unsafe {
            let hwnd = target.window as HWND;
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            let hit = WindowFromPoint(POINT {
                x: target.point[0],
                y: target.point[1],
            });
            let child_ok = target.allow_occluded
                || target.child_rect.is_none_or(|r| {
                    hit as usize == target.child && rect(target.child as HWND) == Some(r)
                });
            // One property read from the retained element is cheaper and safer than a new tree walk.
            let element_ok = match (&target.element, target.element_rect) {
                (Some(e), Some(r)) => {
                    e.CurrentBoundingRectangle()
                        .is_ok_and(|b| [b.left, b.top, b.right, b.bottom] == r)
                        && e.CurrentIsOffscreen().is_ok_and(|b| !b.as_bool())
                }
                _ => true,
            };
            if pid != target.process
                || !fresh(
                    target,
                    rect(hwnd),
                    GetAncestor(hit, GA_ROOT) as usize,
                    child_ok && element_ok,
                )
            {
                return Err(format!("STALE_LABEL: label {label} moved, disappeared or is occluded; take a new Snapshot before input."));
            }
        }
        Ok(target.point)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn label_requires_unchanged_window_hit_and_element() {
        let l = Label {
            point: [20, 30],
            window: 7,
            process: 1,
            window_rect: [0, 0, 100, 100],
            bounds: [10, 20, 30, 40],
            child: 0,
            child_rect: None,
            #[cfg(windows)]
            element: None,
            element_rect: None,
            allow_occluded: false,
        };
        assert!(fresh(&l, Some(l.window_rect), 7, true));
        assert!(!fresh(&l, None, 7, true));
        assert!(!fresh(&l, Some([1, 0, 101, 100]), 7, true));
        assert!(!fresh(&l, Some(l.window_rect), 8, true));
        assert!(!fresh(&l, Some(l.window_rect), 7, false));
        let bg = Label { allow_occluded: true, ..l.clone() };
        assert!(fresh(&bg, Some(bg.window_rect), 99, true));
    }

    #[test]
    fn snapshot_id_is_monotonic_and_owner_scoped() {
        let mut labels = Labels::default();
        labels.select_owner("c1:chat1");
        let s1 = labels.next_snapshot_id();
        labels.replace_with_id(s1.clone(), HashMap::new());
        assert_eq!(s1, "s1");
        assert!(labels.verify_snapshot_id(Some("s1")).is_ok());
        assert!(labels.verify_snapshot_id(Some("s0")).unwrap_err().starts_with("STALE_REVISION"));
        labels.select_owner("c2:chat2");
        assert!(labels.verify_snapshot_id(Some("s1")).unwrap_err().starts_with("STALE_REVISION"));
        let s2 = labels.next_snapshot_id();
        labels.replace_with_id(s2.clone(), HashMap::new());
        assert_eq!(s2, "s2");
        labels.select_owner("c1:chat1");
        assert!(labels.verify_snapshot_id(Some("s1")).is_ok());
    }
}
