use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::storage;

/// Thread-safe, lock-minimal telemetry and privacy-safe diagnostic logger shared between
/// the async RDP connector/session worker, virtual channels, and the GUI window.
///
/// Never stores or logs hostnames, IP addresses, usernames, or passwords.
#[derive(Debug)]
pub struct SessionTelemetry {
    audio_status: Mutex<String>,
    graphics_codec: Mutex<String>,
    dvc_channels: Mutex<Vec<String>>,
    static_channels: Mutex<Vec<String>>,
    wave_packets: AtomicU64,
    first_codec_logged: AtomicBool,
    egfx_frames: AtomicU64,
    egfx_decode_us: AtomicU64,
}

impl SessionTelemetry {
    pub fn new(audio_enabled: bool, remotefx_enabled: bool, adaptive_gfx_enabled: bool) -> Self {
        let initial_audio = if audio_enabled {
            "Waiting for host"
        } else {
            "Off"
        };
        let initial_codec = if adaptive_gfx_enabled {
            "EGFX H.264 (requested)"
        } else if remotefx_enabled {
            "RemoteFX (requested)"
        } else {
            "Bitmap (requested)"
        };

        reset_session_log();

        Self {
            audio_status: Mutex::new(initial_audio.to_owned()),
            graphics_codec: Mutex::new(initial_codec.to_owned()),
            dvc_channels: Mutex::new(Vec::new()),
            static_channels: Mutex::new(Vec::new()),
            wave_packets: AtomicU64::new(0),
            first_codec_logged: AtomicBool::new(false),
            egfx_frames: AtomicU64::new(0),
            egfx_decode_us: AtomicU64::new(0),
        }
    }

    pub fn record_egfx_frame(&self, decode_elapsed: std::time::Duration) {
        self.egfx_frames.fetch_add(1, Ordering::Relaxed);
        let us = u64::try_from(decode_elapsed.as_micros()).unwrap_or(u64::MAX);
        self.egfx_decode_us.fetch_add(us, Ordering::Relaxed);
    }

    pub fn take_egfx_perf_delta(&self) -> (u64, u64) {
        let frames = self.egfx_frames.swap(0, Ordering::AcqRel);
        let us = self.egfx_decode_us.swap(0, Ordering::AcqRel);
        (frames, us)
    }

    pub fn set_audio_status(&self, status: impl Into<String>) {
        if let Ok(mut guard) = self.audio_status.lock() {
            *guard = status.into();
        }
    }

    pub fn audio_status(&self) -> String {
        self.audio_status
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|p| p.into_inner().clone())
    }

    pub fn record_wave_packet(&self) -> u64 {
        self.wave_packets.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn wave_packets(&self) -> u64 {
        self.wave_packets.load(Ordering::Relaxed)
    }

    pub fn set_graphics_codec(&self, codec: &str) {
        if let Ok(mut guard) = self.graphics_codec.lock() {
            if guard.as_str() != codec {
                *guard = codec.to_owned();
                if !self.first_codec_logged.swap(true, Ordering::AcqRel) {
                    session_log(&format!("First active graphics codec observed: {codec}"));
                } else {
                    session_log(&format!("Graphics codec switched to: {codec}"));
                }
            }
        }
    }

    pub fn graphics_codec(&self) -> String {
        self.graphics_codec
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|p| p.into_inner().clone())
    }

    pub fn set_static_channels(&self, channels: Vec<String>) {
        if let Ok(mut guard) = self.static_channels.lock() {
            *guard = channels;
        }
    }

    pub fn record_dvc_opened(&self, channel_name: &str, channel_id: u32, accepted: bool) {
        if let Ok(mut guard) = self.dvc_channels.lock() {
            let entry = if accepted {
                format!("{channel_name} (#{channel_id})")
            } else {
                format!("{channel_name} (#{channel_id}, rejected)")
            };
            if !guard.contains(&entry) {
                guard.push(entry);
            }
        }
    }

    #[cfg(test)]
    pub fn dvc_summary(&self) -> String {
        self.dvc_channels
            .lock()
            .map(|g| g.join(", "))
            .unwrap_or_default()
    }
}

pub fn session_log_path() -> Option<PathBuf> {
    let mut path = storage::profiles_path()?;
    path.set_file_name("session.log");
    Some(path)
}

pub fn reset_session_log() {
    if let Some(path) = session_log_path() {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(&path, "=== RustRDP session start ===\n");
    }
}

pub fn session_log(msg: &str) {
    if let Some(path) = session_log_path() {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() % 86_400)
            .unwrap_or(0);
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "[{secs:05}s] {msg}");
        }
    }
}
