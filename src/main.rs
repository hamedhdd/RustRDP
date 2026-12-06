#![cfg_attr(all(not(test), target_os = "windows"), windows_subsystem = "windows")]

mod config;
mod connector;
mod error;
mod gui;
mod input;
mod network;
mod renderer;
mod session;
mod storage;
mod tls;

use std::sync::Arc;

use clap::Parser;
use tokio::sync::{mpsc, watch};
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

use crate::config::{CliArgs, RdpConfig};
use crate::connector::connect_rdp;
use crate::error::Result;
use crate::gui::run_gui;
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

    if args.headless {
        let cfg = RdpConfig::from_cli(args)?;
        info!(host = %cfg.host, port = cfg.port, "starting RDP client in headless mode");

        let (_frame_tx, _frame_rx) = watch::channel::<Option<Arc<FrameSnapshot>>>(None);
        let (_input_tx, input_rx) = mpsc::unbounded_channel();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let local = tokio::task::LocalSet::new();
        return local.block_on(&rt, async move {
            let connected = connect_rdp(&cfg).await?;
            let sink = Box::new(WatchFramebufferSink::new(
                _frame_tx,
                cfg.screenshot.clone(),
                None,
            ));
            run_active_session(connected, input_rx, sink).await
        });
    }

    run_gui(args)
}
