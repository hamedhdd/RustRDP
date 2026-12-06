mod config;
mod connector;
mod error;
mod gui;
mod input;
mod network;
mod renderer;
mod session;
mod tls;

use std::sync::Arc;

use clap::Parser;
use tokio::sync::{mpsc, watch};
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

use crate::config::{CliArgs, RdpConfig};
use crate::connector::connect_rdp;
use crate::error::Result;
use crate::gui::{create_event_loop, run_window_loop, RdpUiEvent, RdpWindowApp};
use crate::renderer::{FrameSnapshot, WatchFramebufferSink};
use crate::session::run_active_session;

fn init_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

fn main() {
    init_logging();

    if let Err(err) = run() {
        error!(error = %err, "rust-rdp-client exited with error");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let args = CliArgs::parse();
    let cfg = RdpConfig::from_cli(args)?;

    let (frame_tx, frame_rx) = watch::channel::<Option<Arc<FrameSnapshot>>>(None);
    let (input_tx, input_rx) = mpsc::unbounded_channel();

    if cfg.headless {
        info!(host = %cfg.host, port = cfg.port, "starting RDP client in headless mode");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let local = tokio::task::LocalSet::new();
        return local.block_on(&rt, async move {
            let connected = connect_rdp(&cfg).await?;
            let sink = Box::new(WatchFramebufferSink::new(frame_tx, cfg.screenshot.clone(), None));
            run_active_session(connected, input_rx, sink).await
        });
    }

    let (event_loop, proxy) = create_event_loop()?;
    let redraw_proxy = proxy.clone();
    let end_proxy = proxy;

    let session_cfg = cfg.clone();
    let _session_thread = std::thread::Builder::new()
        .name("rdp-session".to_owned())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    error!(error = %e, "failed to create tokio runtime");
                    let _ = end_proxy.send_event(RdpUiEvent::SessionEnded);
                    return;
                }
            };

            let local = tokio::task::LocalSet::new();
            let result = local.block_on(&rt, async move {
                let notify_redraw: Box<dyn Fn() + Send> = Box::new(move || {
                    let _ = redraw_proxy.send_event(RdpUiEvent::FrameUpdated);
                });

                let connected = connect_rdp(&session_cfg).await?;
                let sink = Box::new(WatchFramebufferSink::new(
                    frame_tx,
                    session_cfg.screenshot.clone(),
                    Some(notify_redraw),
                ));
                run_active_session(connected, input_rx, sink).await
            });

            if let Err(ref e) = result {
                error!(error = %e, "RDP session failed");
            }
            let _ = end_proxy.send_event(RdpUiEvent::SessionEnded);
        })?;

    let title = format!("Rust RDP Client — {}:{}", cfg.host, cfg.port);
    let mut app = RdpWindowApp::new(title, cfg.width, cfg.height, frame_rx, input_tx);
    run_window_loop(event_loop, &mut app)?;

    Ok(())
}
