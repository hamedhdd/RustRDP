#![cfg_attr(all(not(test), target_os = "windows"), windows_subsystem = "windows")]

mod artwork;
mod audio;
mod clearcodec;
mod clipboard;
mod config;
mod connector;
mod credentials;
mod drive;
mod dvc;
mod egfx;
mod error;
mod graphics;
mod gui;
mod h264_mf;
mod input;
mod keyboard_hook;
mod monitors;
mod network;
mod rdp_file;
mod renderer;
mod session;
mod session_window;
mod software_host;
mod storage;
mod telemetry;
mod theme;
mod tls;
mod updater;

use std::sync::Arc;

use clap::Parser;
use tokio::sync::mpsc;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

use crate::config::{AudioMode, CliArgs, RdpConfig};
use crate::connector::connect_rdp;
use crate::error::Result;
use crate::gui::run_gui;
use crate::renderer::{SharedFramebuffer, SharedFramebufferSink};
use crate::session::run_active_session;
use crate::telemetry::SessionTelemetry;

fn init_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

fn main() {
    init_logging();
    install_crash_reporter();
    updater::cleanup_previous_binary();

    if let Err(err) = run() {
        let msg = format!("RustRDP could not start:\n\n{err}");
        error!(error = %err, "RustRDP exited with error");
        report_fatal_error(&msg);
        std::process::exit(1);
    }
}

pub(crate) static SUPPRESS_CRASH_DIALOG: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn install_crash_reporter() {
    std::panic::set_hook(Box::new(|info| {
        if SUPPRESS_CRASH_DIALOG.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let msg = format!("RustRDP encountered an unexpected error:\n\n{info}");
        report_fatal_error(&msg);
    }));
}

pub(crate) fn report_fatal_error(message: &str) {
    // Persist error to %APPDATA%\rust-rdp-client\last_error.log (or ~/.config/...)
    if let Some(mut path) = storage::profiles_path() {
        path.set_file_name("last_error.log");
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&path, message);
    }

    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
        let title: Vec<u16> = "RustRDP — Error\0".encode_utf16().collect();
        let body: Vec<u16> = format!("{message}\0").encode_utf16().collect();
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                body.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }
}

fn run() -> Result<()> {
    let args = CliArgs::parse();

    if args.headless {
        let cfg = RdpConfig::from_cli(args)?;
        info!(host = %cfg.host, port = cfg.port, "starting RDP client in headless mode");

        let fb = SharedFramebuffer::new();
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (_clip_tx, clip_rx) = mpsc::unbounded_channel();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let local = tokio::task::LocalSet::new();
        return local.block_on(&rt, async move {
            let telemetry = Arc::new(SessionTelemetry::new(
                cfg.resources.audio_mode == AudioMode::PlayLocal,
                cfg.experience.remotefx,
                cfg.experience.adaptive_gfx,
            ));
            let connected = connect_rdp(
                &cfg,
                None,
                None,
                false,
                Some(Arc::clone(&fb)),
                None,
                Arc::clone(&telemetry),
            )
            .await?;
            let sink = Box::new(SharedFramebufferSink::new(fb, cfg.screenshot.clone(), None));
            run_active_session(connected, cmd_rx, clip_rx, None, sink, telemetry).await
        });
    }

    run_gui(args)
}
