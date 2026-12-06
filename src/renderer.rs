use std::path::{Path, PathBuf};
use std::sync::Arc;

use image::{ImageBuffer, Rgba};
use tokio::sync::watch;
use tracing::{error, info};

use crate::error::Result;

/// Immutable RGBA32 snapshot of the remote desktop framebuffer.
#[derive(Debug, Clone)]
pub struct FrameSnapshot {
    pub width: u16,
    pub height: u16,
    pub rgba: Vec<u8>,
}

/// Abstraction for consuming decoded remote desktop frames (DIP/OCP).
pub trait FramebufferSink: Send {
    fn on_frame(&mut self, frame: FrameSnapshot);
    fn on_terminated(&mut self, reason: String);
}

/// Publishes decoded frames to a `watch` channel for GUI or headless consumers,
/// and optionally writes the first rendered frame to a PNG file.
pub struct WatchFramebufferSink {
    frame_tx: watch::Sender<Option<Arc<FrameSnapshot>>>,
    screenshot_path: Option<PathBuf>,
    screenshot_saved: bool,
    notify_redraw: Option<Box<dyn Fn() + Send>>,
}

impl WatchFramebufferSink {
    pub fn new(
        frame_tx: watch::Sender<Option<Arc<FrameSnapshot>>>,
        screenshot_path: Option<PathBuf>,
        notify_redraw: Option<Box<dyn Fn() + Send>>,
    ) -> Self {
        Self {
            frame_tx,
            screenshot_path,
            screenshot_saved: false,
            notify_redraw,
        }
    }
}

impl FramebufferSink for WatchFramebufferSink {
    fn on_frame(&mut self, frame: FrameSnapshot) {
        if !self.screenshot_saved {
            if let Some(ref path) = self.screenshot_path {
                match save_png(&frame, path) {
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

        let _ = self.frame_tx.send(Some(Arc::new(frame)));
        if let Some(ref notify) = self.notify_redraw {
            notify();
        }
    }

    fn on_terminated(&mut self, reason: String) {
        info!(%reason, "RDP session terminated");
    }
}

/// Saves an RGBA32 `FrameSnapshot` as a PNG image.
pub fn save_png(frame: &FrameSnapshot, path: &Path) -> Result<()> {
    let img: ImageBuffer<Rgba<u8>, _> =
        ImageBuffer::from_raw(u32::from(frame.width), u32::from(frame.height), frame.rgba.as_slice())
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
    fn frame_snapshot_preserves_dimensions_and_rgba() {
        let snap = FrameSnapshot {
            width: 2,
            height: 1,
            rgba: vec![255, 0, 0, 255, 0, 128, 64, 255],
        };
        assert_eq!(snap.width, 2);
        assert_eq!(snap.height, 1);
        assert_eq!(snap.rgba.len(), 8);
    }
}
