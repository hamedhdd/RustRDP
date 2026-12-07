use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use eframe::egui::{Color32, ColorImage};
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

/// Single-pass decoded pixel payload ready to upload to the GPU texture without scratch copies.
#[derive(Debug)]
pub enum PendingColorImage {
    Full {
        width: u16,
        height: u16,
        image: ColorImage,
    },
    Partial {
        x: usize,
        y: usize,
        image: ColorImage,
    },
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

    /// Returns the current decoded framebuffer dimensions `(width, height)`, or `(0, 0)` before the first frame.
    pub fn dimensions(&self) -> (u16, u16) {
        let state = match self.inner.lock() {
            Ok(s) => s,
            Err(poisoned) => poisoned.into_inner(),
        };
        (state.width, state.height)
    }

    /// Returns `true` if there is an unconsumed dirty region or full frame update waiting.
    pub fn has_pending_update(&self) -> bool {
        let state = match self.inner.lock() {
            Ok(s) => s,
            Err(poisoned) => poisoned.into_inner(),
        };
        state.full_dirty || state.dirty_rect.is_some()
    }

    /// Direct zero-allocation fast-path blit from the shared RGBA32 framebuffer straight into a
    /// `softbuffer` XRGB (`0x00RRGGBB`) pixel slice (used by the CPU GDI host to bypass `egui`
    /// software mesh rasterization completely).
    ///
    /// - `target`: `[dst_x, dst_y, dst_rect_w, dst_rect_h]` in physical pixels within `dst`.
    /// - `force_full`: blits the entire `target` rect even when only a partial dirty rect changed
    ///   (e.g., on window resize, scroll, or first frame).
    /// - Returns the exact physical pixel damage rect `[x, y, w, h]` written into `dst`, or `None`
    ///   if no pixels needed updating.
    pub fn blit_to_xrgb(
        &self,
        dst: &mut [u32],
        dst_stride: usize,
        dst_height: usize,
        target: [usize; 4],
        force_full: bool,
    ) -> Option<[usize; 4]> {
        self.repaint_pending.store(false, Ordering::Release);

        let mut state = match self.inner.lock() {
            Ok(s) => s,
            Err(poisoned) => poisoned.into_inner(),
        };

        let src_w = usize::from(state.width);
        let src_h = usize::from(state.height);
        if src_w == 0 || src_h == 0 || state.rgba.len() < src_w * src_h * 4 {
            return None;
        }

        let [tx, ty, tw, th] = target;
        if tw == 0 || th == 0 || dst_stride == 0 || dst_height == 0 {
            return None;
        }

        let dirty = if force_full || state.full_dirty {
            state.full_dirty = false;
            state.dirty_rect = None;
            DirtyRect {
                x: 0,
                y: 0,
                width: src_w,
                height: src_h,
            }
        } else if let Some(rect) = state.dirty_rect.take() {
            rect
        } else {
            return None;
        };

        // Fast 1:1 native pixel path (zero scaling math, tight auto-vectorized loop)
        if tw == src_w && th == src_h {
            let x0 = dirty.x.min(src_w);
            let y0 = dirty.y.min(src_h);
            let x1 = (dirty.x + dirty.width).min(src_w);
            let y1 = (dirty.y + dirty.height).min(src_h);

            let dx0 = (tx + x0).min(dst_stride);
            let dy0 = (ty + y0).min(dst_height);
            let dx1 = (tx + x1).min(dst_stride);
            let dy1 = (ty + y1).min(dst_height);
            if dx0 >= dx1 || dy0 >= dy1 {
                return None;
            }
            let copy_w = dx1 - dx0;
            let src_x0 = dx0 - tx;

            for dy in dy0..dy1 {
                let sy = dy - ty;
                let src_row_start = (sy * src_w + src_x0) * 4;
                let src_row = &state.rgba[src_row_start..src_row_start + copy_w * 4];
                let dst_row_start = dy * dst_stride + dx0;
                let dst_row = &mut dst[dst_row_start..dst_row_start + copy_w];
                for (dst_px, src_px) in dst_row.iter_mut().zip(src_row.chunks_exact(4)) {
                    *dst_px = ((src_px[0] as u32) << 16)
                        | ((src_px[1] as u32) << 8)
                        | (src_px[2] as u32);
                }
            }

            return Some([dx0, dy0, dx1 - dx0, dy1 - dy0]);
        }

        // Fixed-point 16.16 integer nearest-neighbor scaled path (only updates affected destination rows/cols)
        let dx0 = (tx + (dirty.x * tw) / src_w).min(dst_stride);
        let dy0 = (ty + (dirty.y * th) / src_h).min(dst_height);
        let dx1 = (tx + ((dirty.x + dirty.width) * tw).div_ceil(src_w))
            .min(tx + tw)
            .min(dst_stride);
        let dy1 = (ty + ((dirty.y + dirty.height) * th).div_ceil(src_h))
            .min(ty + th)
            .min(dst_height);
        if dx0 >= dx1 || dy0 >= dy1 {
            return None;
        }

        let step_x = ((src_w as u64) << 16) / (tw as u64);
        let step_y = ((src_h as u64) << 16) / (th as u64);
        let x_start_fp = ((dx0 - tx) as u64) * step_x;

        for dy in dy0..dy1 {
            let sy = ((((dy - ty) as u64) * step_y) >> 16).min((src_h - 1) as u64) as usize;
            let src_row_base = sy * src_w * 4;
            let dst_row_start = dy * dst_stride + dx0;
            let dst_row = &mut dst[dst_row_start..dst_row_start + (dx1 - dx0)];
            let mut sx_fp = x_start_fp;
            for dst_px in dst_row.iter_mut() {
                let sx = (sx_fp >> 16).min((src_w - 1) as u64) as usize;
                let off = src_row_base + sx * 4;
                *dst_px = ((state.rgba[off] as u32) << 16)
                    | ((state.rgba[off + 1] as u32) << 8)
                    | (state.rgba[off + 2] as u32);
                sx_fp += step_x;
            }
        }

        Some([dx0, dy0, dx1 - dx0, dy1 - dy0])
    }

    /// Restores a specific physical destination rectangle `[cx, cy, cw, ch]` from the current
    /// framebuffer without consuming pending dirty-rect state. Used by the direct GDI software host
    /// to cleanly erase floating connection bars, tooltips, and popovers before compositing overlays.
    pub fn restore_dst_region_xrgb(
        &self,
        dst: &mut [u32],
        dst_stride: usize,
        dst_height: usize,
        target: [usize; 4],
        clip_dst: [usize; 4],
    ) {
        let [cx, cy, cw, ch] = clip_dst;
        let rx0 = cx.min(dst_stride);
        let ry0 = cy.min(dst_height);
        let rx1 = (cx + cw).min(dst_stride);
        let ry1 = (cy + ch).min(dst_height);
        if rx0 >= rx1 || ry0 >= ry1 {
            return;
        }

        // First clear letterbox margins within clip_dst to black so overlays outside target never ghost
        for dy in ry0..ry1 {
            let row_start = dy * dst_stride;
            dst[row_start + rx0..row_start + rx1].fill(0x0000_0000);
        }

        let state = match self.inner.lock() {
            Ok(s) => s,
            Err(poisoned) => poisoned.into_inner(),
        };
        let src_w = usize::from(state.width);
        let src_h = usize::from(state.height);
        let [tx, ty, tw, th] = target;
        if src_w == 0 || src_h == 0 || tw == 0 || th == 0 || state.rgba.len() < src_w * src_h * 4 {
            return;
        }

        let dx0 = rx0.max(tx);
        let dy0 = ry0.max(ty);
        let dx1 = rx1.min(tx + tw);
        let dy1 = ry1.min(ty + th);
        if dx0 >= dx1 || dy0 >= dy1 {
            return;
        }

        if tw == src_w && th == src_h {
            let copy_w = dx1 - dx0;
            let src_x0 = dx0 - tx;
            for dy in dy0..dy1 {
                let sy = dy - ty;
                let src_row_start = (sy * src_w + src_x0) * 4;
                let src_row = &state.rgba[src_row_start..src_row_start + copy_w * 4];
                let dst_row_start = dy * dst_stride + dx0;
                let dst_row = &mut dst[dst_row_start..dst_row_start + copy_w];
                for (dst_px, src_px) in dst_row.iter_mut().zip(src_row.chunks_exact(4)) {
                    *dst_px = ((src_px[0] as u32) << 16)
                        | ((src_px[1] as u32) << 8)
                        | (src_px[2] as u32);
                }
            }
            return;
        }

        let step_x = ((src_w as u64) << 16) / (tw as u64);
        let step_y = ((src_h as u64) << 16) / (th as u64);
        let x_start_fp = ((dx0 - tx) as u64) * step_x;

        for dy in dy0..dy1 {
            let sy = ((((dy - ty) as u64) * step_y) >> 16).min((src_h - 1) as u64) as usize;
            let src_row_base = sy * src_w * 4;
            let dst_row_start = dy * dst_stride + dx0;
            let dst_row = &mut dst[dst_row_start..dst_row_start + (dx1 - dx0)];
            let mut sx_fp = x_start_fp;
            for dst_px in dst_row.iter_mut() {
                let sx = (sx_fp >> 16).min((src_w - 1) as u64) as usize;
                let off = src_row_base + sx * 4;
                *dst_px = ((state.rgba[off] as u32) << 16)
                    | ((state.rgba[off + 1] as u32) << 8)
                    | (state.rgba[off + 2] as u32);
                sx_fp += step_x;
            }
        }
    }

    /// Consumes the latest pending update directly into an `egui::ColorImage` in a single pass
    /// so the GPU texture upload avoids intermediate scratch-buffer copies.
    pub fn take_pending_color_image(&self) -> PendingColorImage {
        self.repaint_pending.store(false, Ordering::Release);

        let mut state = match self.inner.lock() {
            Ok(s) => s,
            Err(poisoned) => poisoned.into_inner(),
        };

        if state.full_dirty && state.width > 0 && state.height > 0 {
            let width = state.width;
            let height = state.height;
            state.full_dirty = false;
            state.dirty_rect = None;
            let image = ColorImage::from_rgba_premultiplied(
                [usize::from(width), usize::from(height)],
                &state.rgba,
            );
            return PendingColorImage::Full {
                width,
                height,
                image,
            };
        }

        if let Some(rect) = state.dirty_rect.take() {
            let full_w = usize::from(state.width);
            let stride = full_w * 4;
            let row_bytes = rect.width * 4;
            let mut image = ColorImage::filled([rect.width, rect.height], Color32::BLACK);
            let dst_bytes: &mut [u8] = bytemuck::cast_slice_mut(&mut image.pixels);
            for (local_row, src_row) in (rect.y..(rect.y + rect.height)).enumerate() {
                let src_start = src_row * stride + rect.x * 4;
                let src_end = src_start + row_bytes;
                let dst_start = local_row * row_bytes;
                let dst_end = dst_start + row_bytes;
                if src_end <= state.rgba.len() && dst_end <= dst_bytes.len() {
                    dst_bytes[dst_start..dst_end].copy_from_slice(&state.rgba[src_start..src_end]);
                }
            }
            return PendingColorImage::Partial {
                x: rect.x,
                y: rect.y,
                image,
            };
        }

        PendingColorImage::None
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
    notify_redraw: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl SharedFramebufferSink {
    pub fn new(
        fb: Arc<SharedFramebuffer>,
        screenshot_path: Option<PathBuf>,
        notify_redraw: Option<Arc<dyn Fn() + Send + Sync>>,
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
        assert!(matches!(
            fb.take_pending_color_image(),
            PendingColorImage::Full {
                width: 4,
                height: 4,
                ..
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

        match fb.take_pending_color_image() {
            PendingColorImage::Partial { x, y, image } => {
                assert_eq!((x, y), (0, 0));
                assert_eq!(image.size, [2, 2]);
                assert_eq!(image.pixels[0], Color32::from_rgba_premultiplied(255, 0, 0, 255));
                assert_eq!(image.pixels[3], Color32::from_rgba_premultiplied(0, 255, 0, 255));
            }
            _ => panic!("expected coalesced partial upload"),
        }
    }

    #[test]
    fn direct_xrgb_blit_writes_only_dirty_rect_and_converts_colors() {
        let fb = SharedFramebuffer::new();
        let mut frame = vec![0u8; 8 * 8 * 4];
        let idx = (3 * 8 + 2) * 4;
        frame[idx..idx + 4].copy_from_slice(&[0x12, 0x34, 0x56, 0xFF]);
        fb.write_region(8, 8, &frame, None);

        let mut dst = vec![0u32; 16 * 16];
        let dmg = fb
            .blit_to_xrgb(&mut dst, 16, 16, [4, 2, 8, 8], false)
            .expect("initial full blit");
        assert_eq!(dmg, [4, 2, 8, 8]);
        assert_eq!(dst[(2 + 3) * 16 + (4 + 2)], 0x0012_3456);

        let p_idx = (1 * 8 + 1) * 4;
        frame[p_idx..p_idx + 4].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xFF]);
        fb.write_region(
            8,
            8,
            &frame,
            Some(DirtyRect {
                x: 1,
                y: 1,
                width: 2,
                height: 2,
            }),
        );
        let dmg2 = fb
            .blit_to_xrgb(&mut dst, 16, 16, [4, 2, 8, 8], false)
            .expect("partial blit");
        assert_eq!(dmg2, [5, 3, 2, 2]);
        assert_eq!(dst[(2 + 1) * 16 + (4 + 1)], 0x00AA_BBCC);
    }

    #[test]
    fn restore_dst_region_repaints_overlay_strip_without_consuming_dirty_state() {
        let fb = SharedFramebuffer::new();
        let mut frame = vec![0u8; 8 * 8 * 4];
        for px in frame.chunks_exact_mut(4) {
            px.copy_from_slice(&[0x10, 0x20, 0x30, 0xFF]);
        }
        fb.write_region(8, 8, &frame, None);

        let mut dst = vec![0x00FF_FFFF_u32; 12 * 12];
        // Restore a 4x4 region overlapping both letterbox margin (0..2) and target (2..4)
        fb.restore_dst_region_xrgb(&mut dst, 12, 12, [2, 2, 8, 8], [0, 0, 4, 4]);
        // Letterbox pixels inside clip_dst are cleared to black
        assert_eq!(dst[0], 0x0000_0000);
        // Desktop pixels inside target & clip_dst are restored cleanly
        assert_eq!(dst[2 * 12 + 2], 0x0010_2030);
        // Pixels outside clip_dst remain untouched
        assert_eq!(dst[6 * 12 + 6], 0x00FF_FFFF);
        // Pending dirty flag was NOT consumed
        assert!(fb.has_pending_update());
    }
}
