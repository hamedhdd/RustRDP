use ironrdp::connector::{
    BitmapConfig, ClientConnector, Config, ConnectionResult, Credentials, DesktopSize, ServerName,
};
use ironrdp::pdu::gcc::KeyboardType;
use ironrdp::pdu::rdp::capability_sets::MajorPlatformType;
use ironrdp::pdu::rdp::client_info::{PerformanceFlags, TimezoneInfo};
use ironrdp_tokio::{connect_begin, connect_finalize, mark_as_upgraded, TokioFramed};
use tokio::net::TcpStream;
use tracing::info;

use crate::config::RdpConfig;
use crate::error::Result;
use crate::network::DirectNetworkClient;
use crate::tls::{upgrade_to_tls, RdpTlsStream};

/// Connected RDP session transport and negotiated connection metadata.
pub struct ConnectedSession {
    pub framed: TokioFramed<RdpTlsStream>,
    pub result: ConnectionResult,
}

/// Builds the IronRDP `Config` from validated `RdpConfig`.
pub fn build_connector_config(cfg: &RdpConfig) -> Config {
    let (enable_tls, enable_credssp) = cfg.security_flags();

    Config {
        desktop_size: DesktopSize {
            width: cfg.width,
            height: cfg.height,
        },
        desktop_scale_factor: 100,
        enable_tls,
        enable_credssp,
        credentials: Credentials::UsernamePassword {
            username: cfg.username.clone(),
            password: cfg.password.clone(),
        },
        domain: cfg.domain.clone(),
        client_build: 0,
        client_name: "rust-rdp-client".to_owned(),
        keyboard_type: KeyboardType::IbmEnhanced,
        keyboard_subtype: 0,
        keyboard_functional_keys_count: 12,
        keyboard_layout: 0x0409, // US English
        ime_file_name: String::new(),
        bitmap: Some(BitmapConfig {
            lossy_compression: true,
            color_depth: 32,
            codecs: Default::default(),
        }),
        dig_product_id: String::new(),
        client_dir: "C:\\Windows\\System32\\mstscax.dll".to_owned(), // Protocol string only; no local DLL is loaded
        platform: current_platform(),
        hardware_id: None,
        request_data: None,
        autologon: true,
        enable_audio_playback: false,
        performance_flags: PerformanceFlags::DISABLE_WALLPAPER
            | PerformanceFlags::DISABLE_FULLWINDOWDRAG
            | PerformanceFlags::DISABLE_MENUANIMATIONS,
        license_cache: None,
        timezone_info: TimezoneInfo::default(),
        enable_server_pointer: true,
        pointer_software_rendering: true,
    }
}

fn current_platform() -> MajorPlatformType {
    if cfg!(target_os = "windows") {
        MajorPlatformType::WINDOWS
    } else if cfg!(target_os = "macos") {
        MajorPlatformType::MACINTOSH
    } else {
        MajorPlatformType::UNIX
    }
}

/// Establishes a pure-Rust TCP + X.224 + TLS + CredSSP/NLA + MCS/Capabilities RDP connection.
pub async fn connect_rdp(cfg: &RdpConfig) -> Result<ConnectedSession> {
    let addr = cfg.socket_addr();
    info!(%addr, "connecting TCP socket to RDP server");

    let tcp_stream = TcpStream::connect(&addr).await?;
    tcp_stream.set_nodelay(true)?;
    let client_addr = tcp_stream.local_addr()?;

    let mut framed = TokioFramed::new(tcp_stream);
    let connector_config = build_connector_config(cfg);
    let mut connector = ClientConnector::new(connector_config, client_addr);

    // Phase 1: X.224 Connection Request / Confirm
    let should_upgrade = connect_begin(&mut framed, &mut connector).await?;

    // Phase 2: Pure-Rust TLS Upgrade (rustls)
    let (tcp_stream, leftover) = framed.into_inner();
    let tls_result = upgrade_to_tls(tcp_stream, &cfg.host).await?;
    let mut tls_framed = TokioFramed::new_with_leftover(tls_result.stream, leftover);

    let upgraded = mark_as_upgraded(should_upgrade, &mut connector);

    // Phase 3: CredSSP/NLA + Basic Settings + Channel Join + Licensing + Capabilities Exchange
    let mut network_client = DirectNetworkClient;
    let connection_result = connect_finalize(
        upgraded,
        &mut tls_framed,
        connector,
        ServerName::new(&cfg.host),
        tls_result.server_public_key,
        Some(&mut network_client),
        None,
    )
    .await?;

    info!(
        width = connection_result.desktop_size.width,
        height = connection_result.desktop_size.height,
        "RDP session established"
    );

    Ok(ConnectedSession {
        framed: tls_framed,
        result: connection_result,
    })
}
