use ironrdp::displaycontrol::pdu::{
    DisplayControlMonitorLayout, MonitorLayoutEntry, MonitorOrientation,
};
use serde::{Deserialize, Serialize};

/// Describes a physical display monitor in virtual desktop pixel coordinates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub index: usize,
    pub name: String,
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    pub is_primary: bool,
}

impl MonitorInfo {
    pub fn right(&self) -> i32 {
        self.left.saturating_add(self.width as i32)
    }

    pub fn bottom(&self) -> i32 {
        self.top.saturating_add(self.height as i32)
    }

    pub fn display_label(&self) -> String {
        if self.is_primary {
            format!(
                "Display {} — {}×{} (Primary)",
                self.index + 1,
                self.width,
                self.height
            )
        } else {
            format!("Display {} — {}×{}", self.index + 1, self.width, self.height)
        }
    }
}

/// How monitors are assigned to a remote desktop session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorMode {
    /// Use a single monitor (identified by `selected_monitor_index`).
    Single,
    /// Span across all connected monitors (like Windows RDP "Use all my monitors").
    AllMonitors,
    /// Span across a user-selected subset of monitor indices.
    Selected(Vec<usize>),
}

impl Default for MonitorMode {
    fn default() -> Self {
        Self::Single
    }
}

/// Combined virtual desktop bounding box covering one or more physical monitors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualDesktopBounds {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

/// Enumerates all connected physical display monitors on the current machine.
pub fn enumerate_monitors() -> Vec<MonitorInfo> {
    #[cfg(windows)]
    {
        let mut monitors = enumerate_windows_monitors();
        if !monitors.is_empty() {
            // Sort primary first, then left-to-right, top-to-bottom
            monitors.sort_by_key(|m| (!m.is_primary, m.left, m.top));
            for (idx, m) in monitors.iter_mut().enumerate() {
                m.index = idx;
            }
            return monitors;
        }
    }

    vec![MonitorInfo {
        index: 0,
        name: "Primary".to_owned(),
        left: 0,
        top: 0,
        width: 1920,
        height: 1080,
        is_primary: true,
    }]
}

/// Resolves which `MonitorInfo` entries are active for a given `MonitorMode`.
pub fn resolve_selected_monitors(
    all: &[MonitorInfo],
    mode: &MonitorMode,
    single_index: usize,
) -> Vec<MonitorInfo> {
    if all.is_empty() {
        return Vec::new();
    }

    let mut chosen: Vec<MonitorInfo> = match mode {
        MonitorMode::Single => {
            let m = all.get(single_index).or_else(|| all.first()).cloned();
            m.into_iter().collect()
        }
        MonitorMode::AllMonitors => all.to_vec(),
        MonitorMode::Selected(indices) => {
            let mut list: Vec<MonitorInfo> = indices
                .iter()
                .filter_map(|&idx| all.get(idx).cloned())
                .collect();
            if list.is_empty() {
                if let Some(first) = all.first() {
                    list.push(first.clone());
                }
            }
            list
        }
    };

    // Ensure exactly one monitor is marked primary for MS-RDPEDISP compliance
    if !chosen.iter().any(|m| m.is_primary) {
        if let Some(first) = chosen.first_mut() {
            first.is_primary = true;
        }
    }
    chosen
}

/// Computes the combined virtual bounding box of the selected monitors.
pub fn combined_bounds(monitors: &[MonitorInfo]) -> Option<VirtualDesktopBounds> {
    let first = monitors.first()?;
    let mut min_l = first.left;
    let mut min_t = first.top;
    let mut max_r = first.right();
    let mut max_b = first.bottom();

    for m in &monitors[1..] {
        min_l = min_l.min(m.left);
        min_t = min_t.min(m.top);
        max_r = max_r.max(m.right());
        max_b = max_b.max(m.bottom());
    }

    let raw_w = (max_r - min_l).max(200) as u32;
    let raw_h = (max_b - min_t).max(200) as u32;
    let (width, height) = MonitorLayoutEntry::adjust_display_size(raw_w, raw_h);

    Some(VirtualDesktopBounds {
        left: min_l,
        top: min_t,
        width,
        height,
    })
}

/// Converts selected local monitors into an MS-RDPEDISP `DisplayControlMonitorLayout` PDU.
/// Normalizes coordinates so the primary monitor sits at `(0, 0)` as required by the spec.
pub fn build_display_control_layout(
    monitors: &[MonitorInfo],
) -> Option<DisplayControlMonitorLayout> {
    if monitors.is_empty() {
        return None;
    }

    let primary = monitors
        .iter()
        .find(|m| m.is_primary)
        .unwrap_or(&monitors[0]);
    let origin_x = primary.left;
    let origin_y = primary.top;

    let mut entries = Vec::with_capacity(monitors.len());
    let mut primary_assigned = false;

    for m in monitors {
        let (w, h) = MonitorLayoutEntry::adjust_display_size(m.width, m.height);
        let orientation = if w >= h {
            MonitorOrientation::Landscape
        } else {
            MonitorOrientation::Portrait
        };

        let is_this_primary = !primary_assigned && std::ptr::eq(m, primary);
        if is_this_primary {
            primary_assigned = true;
            if let Ok(entry) = MonitorLayoutEntry::new_primary(w, h) {
                entries.push(entry.with_orientation(orientation));
            }
        } else {
            let rel_x = m.left.saturating_sub(origin_x);
            let rel_y = m.top.saturating_sub(origin_y);
            if let Ok(entry) = MonitorLayoutEntry::new_secondary(w, h) {
                if let Ok(positioned) = entry.with_position(rel_x, rel_y) {
                    entries.push(positioned.with_orientation(orientation));
                }
            }
        }
    }

    if entries.is_empty() {
        return None;
    }
    DisplayControlMonitorLayout::new(&entries).ok()
}

#[cfg(windows)]
fn enumerate_windows_monitors() -> Vec<MonitorInfo> {
    use windows_sys::Win32::Foundation::{BOOL, LPARAM, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
    };

    const MONITORINFOF_PRIMARY: u32 = 1;

    unsafe extern "system" fn callback(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let list = unsafe { &mut *(data as *mut Vec<MonitorInfo>) };
        let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;

        if unsafe { GetMonitorInfoW(hmonitor, &mut info.monitorInfo) } != 0 {
            let r = info.monitorInfo.rcMonitor;
            let width = (r.right - r.left).max(1) as u32;
            let height = (r.bottom - r.top).max(1) as u32;
            let is_primary = (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;

            let nul_pos = info
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.szDevice.len());
            let name = String::from_utf16_lossy(&info.szDevice[..nul_pos])
                .trim_start_matches(r"\\.\")
                .to_owned();

            list.push(MonitorInfo {
                index: list.len(),
                name,
                left: r.left,
                top: r.top,
                width,
                height,
                is_primary,
            });
        }

        1 // TRUE: continue enumeration
    }

    let mut monitors: Vec<MonitorInfo> = Vec::new();
    let ptr = (&mut monitors as *mut Vec<MonitorInfo>) as LPARAM;
    unsafe {
        EnumDisplayMonitors(std::ptr::null_mut(), std::ptr::null(), Some(callback), ptr);
    }
    monitors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_dual_monitor_bounds_and_rdpedisp_layout() {
        let monitors = vec![
            MonitorInfo {
                index: 0,
                name: "DISPLAY1".to_owned(),
                left: 0,
                top: 0,
                width: 1920,
                height: 1080,
                is_primary: true,
            },
            MonitorInfo {
                index: 1,
                name: "DISPLAY2".to_owned(),
                left: 1920,
                top: 0,
                width: 1920,
                height: 1080,
                is_primary: false,
            },
        ];

        let bounds = combined_bounds(&monitors).expect("bounds");
        assert_eq!(bounds.left, 0);
        assert_eq!(bounds.top, 0);
        assert_eq!(bounds.width, 3840);
        assert_eq!(bounds.height, 1080);

        let layout = build_display_control_layout(&monitors).expect("layout");
        assert_eq!(layout.monitors().len(), 2);
    }
}
