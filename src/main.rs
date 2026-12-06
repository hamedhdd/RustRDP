#![cfg_attr(all(not(test), target_os = "windows"), windows_subsystem = "windows")]

mod artwork;
mod clipboard;
mod config;
mod connector;
mod drive;
mod error;
mod gui;
mod input;
mod monitors;
mod network;
mod renderer;
mod session;
mod session_window;
mod storage;
mod theme;
mod tls;

use clap::Parser;
use tokio::sync::mpsc;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

use crate::config::{CliArgs, RdpConfig};
use crate::connector::connect_rdp;
use crate::error::Result;
use crate::gui::run_gui;
use crate::renderer::ChannelFramebufferSink;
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

    if args.headless {
        let cfg = RdpConfig::from_cli(args)?;
        info!(host = %cfg.host, port = cfg.port, "starting RDP client in headless mode");

        let (update_tx, _update_rx) = mpsc::unbounded_channel();
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (_clip_tx, clip_rx) = mpsc::unbounded_channel();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let local = tokio::task::LocalSet::new();
        return local.block_on(&rt, async move {
            let connected = connect_rdp(&cfg, None).await?;
            let sink = Box::new(ChannelFramebufferSink::new(
                update_tx,
                cfg.screenshot.clone(),
                None,
            ));
            run_active_session(connected, cmd_rx, clip_rx, sink).await
        });
    }

    run_gui(args)
}
