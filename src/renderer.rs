use std::path::{Path, PathBuf};

use image::{ImageBuffer, Rgba};
use tokio::sync::mpsc;
use tracing::{error, info};

use crate::error::Result;

/// Immutable RGBA32 snapshot of the full remote desktop framebuffer.
#[derive(Debug, Clone)]
pub struct FrameSnapshot {
    pub width: u16,
    pub height: u16,
    pub rgba: Vec<u8>,
}

/// Incremental or full framebuffer update pushed to the UI renderer.
/// Partial updates avoid cloning and re-uploading the full framebuffer on small changes.
#[derive(Debug, Clone)]
pub enum FrameUpdate {
    Full(FrameSnapshot),
    Partial {
        x: usize,
        y: usize,
        width: usize,
        height: usize,
        rgba: Vec<u8>,
    },
}

/// Abstraction for consuming decoded remote desktop updates (DIP/OCP).
pub trait FramebufferSink: Send {
    fn on_update(&mut self, update: FrameUpdate);
    fn on_terminated(&mut self, reason: String);
}

/// Publishes incremental/full frame updates to an `mpsc` channel for the GUI thread
/// and optionally saves the first full frame to a PNG file.
pub struct ChannelFramebufferSink {
    update_tx: mpsc::UnboundedSender<FrameUpdate>,
    screenshot_path: Option<PathBuf>,
    screenshot_saved: bool,
    notify_redraw: Option<Box<dyn Fn() + Send>>,
}

impl ChannelFramebufferSink {
    pub fn new(
        update_tx: mpsc::UnboundedSender<FrameUpdate>,
        screenshot_path: Option<PathBuf>,
        notify_redraw: Option<Box<dyn Fn() + Send>>,
    ) -> Self {
        Self {
            update_tx,
            screenshot_path,
            screenshot_saved: false,
            notify_redraw,
        }
    }
}

impl FramebufferSink for ChannelFramebufferSink {
    fn on_update(&mut self, update: FrameUpdate) {
        if !self.screenshot_saved {
            if let (Some(path), FrameUpdate::Full(frame)) = (&self.screenshot_path, &update) {
                match save_png(frame, path) {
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

        let _ = self.update_tx.send(update);
        if let Some(ref notify) = self.notify_redraw {
            notify();
        }
    }

    fn on_terminated(&mut self, reason: String) {
        info!(%reason, "RDP session terminated");
    }
}

/// Extracts a tightly-packed RGBA32 sub-rectangle from a full RGBA32 framebuffer.
pub fn extract_rgba_region(
    full_rgba: &[u8],
    full_width: usize,
    x: usize,
    y: usize,
    width: usize,
    height: usize,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(width * height * 4);
    let full_stride = full_width * 4;
    let row_bytes = width * 4;
    for row in y..(y + height) {
        let start = row * full_stride + x * 4;
        let end = start + row_bytes;
        if end <= full_rgba.len() {
            out.extend_from_slice(&full_rgba[start..end]);
        }
    }
    out
}

/// Saves an RGBA32 `FrameSnapshot` as a PNG image.
pub fn save_png(frame: &FrameSnapshot, path: &Path) -> Result<()> {
    let img: ImageBuffer<Rgba<u8>, _> = ImageBuffer::from_raw(
        u32::from(frame.width),
        u32::from(frame.height),
        frame.rgba.as_slice(),
    )
    .ok_or_else(|| {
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
    fn extracts_dirty_subregion_accurately() {
        // 3x2 RGBA image where pixel (1,1) is bright green
        let mut full = vec![0u8; 3 * 2 * 4];
        let idx = (1 * 3 + 1) * 4;
        full[idx..idx + 4].copy_from_slice(&[10, 220, 30, 255]);

        let patch = extract_rgba_region(&full, 3, 1, 1, 1, 1);
        assert_eq!(patch, vec![10, 220, 30, 255]);
    }
}
