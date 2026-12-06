use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use image::{ImageBuffer, Rgba};
use tracing::{error, info};

use crate::error::Result;

/// Bounding dirty rectangle in framebuffer pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirtyRect {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

impl DirtyRect {
    pub fn union(self, other: Self) -> Self {
        let left = self.x.min(other.x);
        let top = self.y.min(other.y);
        let right = (self.x + self.width).max(other.x + other.width);
        let bottom = (self.y + self.height).max(other.y + other.height);
        Self {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        }
    }
}

/// What the UI needs to upload to the GPU on the next VSync frame.
pub enum PendingGpuUpload {
    Full {
        width: u16,
        height: u16,
    },
    Partial(DirtyRect),
    None,
}

/// Coalesced shared RGBA32 framebuffer between the async RDP session thread and the GUI VSync thread.
///
/// Eliminates per-PDU heap allocations and unbounded channel lag: multiple RFX/Surface PDUs arriving
/// within a single display refresh interval are merged into a single in-place dirty region and
/// uploaded to the GPU at most once per VSync frame.
pub struct SharedFramebuffer {
    inner: Mutex<FramebufferState>,
    repaint_pending: AtomicBool,
}

struct FramebufferState {
    width: u16,
    height: u16,
    rgba: Vec<u8>,
    full_dirty: bool,
    dirty_rect: Option<DirtyRect>,
}

impl SharedFramebuffer {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(FramebufferState {
                width: 0,
                height: 0,
                rgba: Vec::new(),
                full_dirty: false,
                dirty_rect: None,
            }),
            repaint_pending: AtomicBool::new(false),
        })
    }

    /// Writes a dirty rectangle from `src_rgba` into the shared framebuffer in-place
    /// without allocating a new buffer. Returns `true` if the GUI should be woken for repaint.
    pub fn write_region(
        &self,
        full_width: u16,
        full_height: u16,
        src_rgba: &[u8],
        dirty: Option<DirtyRect>,
    ) -> bool {
        let mut state = match self.inner.lock() {
            Ok(s) => s,
            Err(poisoned) => poisoned.into_inner(),
        };

        let resized = state.width != full_width || state.height != full_height;
        let expected_len = usize::from(full_width) * usize::from(full_height) * 4;

        if resized || state.rgba.len() != expected_len || dirty.is_none() {
            state.width = full_width;
            state.height = full_height;
            state.rgba.resize(expected_len, 0);
            let copy_len = expected_len.min(src_rgba.len());
            state.rgba[..copy_len].copy_from_slice(&src_rgba[..copy_len]);
            state.full_dirty = true;
            state.dirty_rect = None;
        } else if let Some(rect) = dirty {
            let full_w = usize::from(full_width);
            let stride = full_w * 4;
            let row_bytes = rect.width * 4;
            for row in rect.y..(rect.y + rect.height) {
                let start = row * stride + rect.x * 4;
                let end = start + row_bytes;
                if end <= src_rgba.len() && end <= state.rgba.len() {
                    state.rgba[start..end].copy_from_slice(&src_rgba[start..end]);
                }
            }

            if !state.full_dirty {
                let merged = match state.dirty_rect {
                    Some(prev) => prev.union(rect),
                    None => rect,
                };
                // Promote to full upload if coalesced region covers >= 65% of the screen
                let dirty_area = merged.width * merged.height;
                let total_area = (usize::from(full_width) * usize::from(full_height)).max(1);
                if dirty_area * 100 >= total_area * 65 {
                    state.full_dirty = true;
                    state.dirty_rect = None;
                } else {
                    state.dirty_rect = Some(merged);
                }
            }
        }

        // Only trigger a repaint wakeup once until the GUI drains the pending update
        !self.repaint_pending.swap(true, Ordering::AcqRel)
    }

    /// Consumes the latest pending update into `scratch` (reusing its allocation)
    /// so the GPU texture upload runs with zero per-frame allocations.
    pub fn take_pending_upload(&self, scratch: &mut Vec<u8>) -> PendingGpuUpload {
        self.repaint_pending.store(false, Ordering::Release);

        let mut state = match self.inner.lock() {
            Ok(s) => s,
            Err(poisoned) => poisoned.into_inner(),
        };

        if state.full_dirty && state.width > 0 && state.height > 0 {
            state.full_dirty = false;
            state.dirty_rect = None;
            scratch.clear();
            scratch.extend_from_slice(&state.rgba);
            return PendingGpuUpload::Full {
                width: state.width,
                height: state.height,
            };
        }

        if let Some(rect) = state.dirty_rect.take() {
            let full_w = usize::from(state.width);
            let stride = full_w * 4;
            let row_bytes = rect.width * 4;
            scratch.clear();
            scratch.reserve(rect.width * rect.height * 4);
            for row in rect.y..(rect.y + rect.height) {
                let start = row * stride + rect.x * 4;
                let end = start + row_bytes;
                if end <= state.rgba.len() {
                    scratch.extend_from_slice(&state.rgba[start..end]);
                }
            }
            return PendingGpuUpload::Partial(rect);
        }

        PendingGpuUpload::None
    }
}

/// Abstraction for consuming decoded remote desktop updates (DIP/OCP).
pub trait FramebufferSink: Send {
    fn on_region(&mut self, width: u16, height: u16, full_rgba: &[u8], dirty: Option<DirtyRect>);
    fn on_terminated(&mut self, reason: String);
}

/// Zero-lag sink writing directly into a coalesced `SharedFramebuffer`.
pub struct SharedFramebufferSink {
    fb: Arc<SharedFramebuffer>,
    screenshot_path: Option<PathBuf>,
    screenshot_saved: bool,
    notify_redraw: Option<Box<dyn Fn() + Send>>,
}

impl SharedFramebufferSink {
    pub fn new(
        fb: Arc<SharedFramebuffer>,
        screenshot_path: Option<PathBuf>,
        notify_redraw: Option<Box<dyn Fn() + Send>>,
    ) -> Self {
        Self {
            fb,
            screenshot_path,
            screenshot_saved: false,
            notify_redraw,
        }
    }
}

impl FramebufferSink for SharedFramebufferSink {
    fn on_region(&mut self, width: u16, height: u16, full_rgba: &[u8], dirty: Option<DirtyRect>) {
        if !self.screenshot_saved {
            if let Some(ref path) = self.screenshot_path {
                match save_png_raw(width, height, full_rgba, path) {
                    Ok(()) => {
                        info!(path = %path.display(), "saved remote desktop screenshot");
                        self.screenshot_saved = true;
                    }
                    Err(e) => {
                        error!(error = %e, path = %path.display(), "failed to save screenshot");
                    }
                }
            }
        }

        let should_notify = self.fb.write_region(width, height, full_rgba, dirty);
        if should_notify {
            if let Some(ref notify) = self.notify_redraw {
                notify();
            }
        }
    }

    fn on_terminated(&mut self, reason: String) {
        info!(%reason, "RDP session terminated");
    }
}

/// Saves raw RGBA32 bytes as a PNG image.
pub fn save_png_raw(width: u16, height: u16, rgba: &[u8], path: &Path) -> Result<()> {
    let img: ImageBuffer<Rgba<u8>, _> =
        ImageBuffer::from_raw(u32::from(width), u32::from(height), rgba).ok_or_else(|| {
            crate::error::RdpClientError::Window(
                "framebuffer byte length does not match dimensions".into(),
            )
        })?;
    img.save(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_multiple_dirty_regions_without_losing_pixels() {
        let fb = SharedFramebuffer::new();
        let mut src = vec![0u8; 4 * 4 * 4];
        // Initial full frame
        assert!(fb.write_region(4, 4, &src, None));
        let mut scratch = Vec::new();
        assert!(matches!(
            fb.take_pending_upload(&mut scratch),
            PendingGpuUpload::Full {
                width: 4,
                height: 4
            }
        ));

        // Two small dirty updates before next VSync
        let p0 = (0 * 4 + 0) * 4;
        src[p0..p0 + 4].copy_from_slice(&[255, 0, 0, 255]);
        assert!(fb.write_region(
            4,
            4,
            &src,
            Some(DirtyRect {
                x: 0,
                y: 0,
                width: 1,
                height: 1
            })
        ));

        let p1 = (1 * 4 + 1) * 4;
        src[p1..p1 + 4].copy_from_slice(&[0, 255, 0, 255]);
        // Second update before VSync should NOT trigger redundant wakeup
        assert!(!fb.write_region(
            4,
            4,
            &src,
            Some(DirtyRect {
                x: 1,
                y: 1,
                width: 1,
                height: 1
            })
        ));

        match fb.take_pending_upload(&mut scratch) {
            PendingGpuUpload::Partial(r) => {
                assert_eq!(
                    r,
                    DirtyRect {
                        x: 0,
                        y: 0,
                        width: 2,
                        height: 2
                    }
                );
                assert_eq!(&scratch[0..4], &[255, 0, 0, 255]);
                assert_eq!(&scratch[12..16], &[0, 255, 0, 255]);
            }
            _ => panic!("expected coalesced partial upload"),
        }
    }
}
