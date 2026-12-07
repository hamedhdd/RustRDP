use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ironrdp::cliprdr::backend::CliprdrBackendFactory;
use ironrdp::cliprdr::Cliprdr;
use ironrdp::connector::{
    BitmapConfig, ClientConnector, Config, ConnectionResult, Credentials, DesktopSize, ServerName,
};
use ironrdp::displaycontrol::client::DisplayControlClient;
use ironrdp::displaycontrol::pdu::DisplayControlPdu;
use ironrdp::dvc::{DrdynvcClient, DvcMessage};
use ironrdp::pdu::gcc::KeyboardType;
use ironrdp::pdu::rdp::capability_sets::{client_codecs_capabilities, MajorPlatformType};
use ironrdp::pdu::rdp::client_info::TimezoneInfo;
use ironrdp::rdpdr::Rdpdr;
use ironrdp::rdpsnd::client::{NoopRdpsndBackend, Rdpsnd};
use ironrdp_tokio::{connect_begin, connect_finalize, mark_as_upgraded, TokioFramed};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tracing::info;

const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_STEP_TIMEOUT: Duration = Duration::from_secs(20);

use crate::audio::{AudioPlayer, WinAudioPlaybackDvc, WinAudioRdpsndChannel};
use crate::config::{AudioMode, RdpConfig};
use crate::drive::LocalDriveBackend;
use crate::error::{RdpClientError, Result};
use crate::network::DirectNetworkClient;
use crate::tls::{fingerprint_matches, upgrade_to_tls, RdpTlsStream};

/// Connected RDP session transport and negotiated connection metadata.
pub struct ConnectedSession {
    pub framed: TokioFramed<RdpTlsStream>,
    pub result: ConnectionResult,
    /// Measured TCP handshake round-trip time in milliseconds.
    pub connect_rtt_ms: u32,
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
        client_name: "RustRDP".to_owned(),
        keyboard_type: KeyboardType::IbmEnhanced,
        keyboard_subtype: 0,
        keyboard_functional_keys_count: 12,
        keyboard_layout: 0x0409, // US English
        ime_file_name: String::new(),
        bitmap: Some(BitmapConfig {
            lossy_compression: cfg.experience.lossy_compression,
            color_depth: cfg.color_depth.bits(),
            codecs: if cfg.experience.remotefx {
                client_codecs_capabilities(&[]).unwrap_or_default()
            } else {
                client_codecs_capabilities(&["remotefx:off"]).unwrap_or_default()
            },
        }),
        dig_product_id: String::new(),
        client_dir: "C:\\Windows\\System32\\mstscax.dll".to_owned(), // Protocol identifier string only
        platform: current_platform(),
        hardware_id: None,
        request_data: None,
        autologon: true,
        enable_audio_playback: cfg.resources.audio_mode == AudioMode::PlayLocal,
        performance_flags: cfg.experience.to_performance_flags(),
        license_cache: None,
        timezone_info: TimezoneInfo::default(),
        // Use the local PC hardware cursor directly (zero latency, no double cursor,
        // and no framebuffer redraw triggered on mouse movement).
        enable_server_pointer: false,
        pointer_software_rendering: false,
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

/// Establishes a pure-Rust TCP + X.224 + TLS + CredSSP/NLA + MCS/Capabilities RDP connection
/// with optional virtual channels (Clipboard, Local Drive, Audio, Dynamic Display Resize).
///
/// When `verify_cert` is `true`, verifies the server's leaf certificate SHA-256 fingerprint
/// against `trusted_fingerprint` BEFORE transmitting any CredSSP/NLA credentials, returning
/// `RdpClientError::UntrustedCertificate` so the UI can display a Trust-On-First-Use prompt.
pub async fn connect_rdp(
    cfg: &RdpConfig,
    clipboard_factory: Option<Box<dyn CliprdrBackendFactory + Send>>,
    trusted_fingerprint: Option<&str>,
    verify_cert: bool,
) -> Result<ConnectedSession> {
    let addr = cfg.socket_addr();
    info!(%addr, "connecting TCP socket to RDP server");

    let connect_started = Instant::now();
    let tcp_stream = timeout(TCP_CONNECT_TIMEOUT, TcpStream::connect(&addr))
        .await
        .map_err(|_| RdpClientError::Timeout("TCP connection".to_owned()))??;
    let connect_rtt_ms = connect_started
        .elapsed()
        .as_millis()
        .min(u128::from(u32::MAX)) as u32;
    tcp_stream.set_nodelay(true)?;
    let client_addr = tcp_stream.local_addr()?;

    let mut framed = TokioFramed::new(tcp_stream);
    let connector_config = build_connector_config(cfg);
    let mut connector = ClientConnector::new(connector_config, client_addr);

    // Optional CLIPRDR (clipboard redirection)
    if cfg.resources.clipboard {
        if let Some(factory) = clipboard_factory {
            let cliprdr = Cliprdr::new(factory.build_cliprdr_backend());
            connector = connector.with_static_channel(cliprdr);
            info!("enabled CLIPRDR clipboard redirection channel");
        }
    }

    // Optional RDPSND (local audio playback over static `rdpsnd` + dynamic `AUDIO_PLAYBACK_DVC`)
    // plus RDPDR companion channel when drive redirection is enabled without local audio.
    let audio_player = if cfg.resources.audio_mode == AudioMode::PlayLocal {
        let player = Arc::new(AudioPlayer::spawn_native());
        connector =
            connector.with_static_channel(WinAudioRdpsndChannel::with_player(Arc::clone(&player)));
        info!("enabled RDPSND native local audio playback (static + DVC)");
        Some(player)
    } else {
        if cfg.resources.redirect_drive {
            connector = connector.with_static_channel(Rdpsnd::new(Box::new(NoopRdpsndBackend)));
        }
        None
    };

    if cfg.resources.redirect_drive {
        let drive_root = PathBuf::from(&cfg.resources.drive_path);
        let share_name = cfg.resources.drive_name.clone();
        let backend = LocalDriveBackend::new(drive_root);
        let rdpdr = Rdpdr::new(Box::new(backend), "RustRDP".to_owned())
            .with_drives(Some(vec![(1, share_name.clone())]));
        connector = connector.with_static_channel(rdpdr);
        info!(share = %share_name, path = %cfg.resources.drive_path, "enabled RDPDR drive redirection");
    }

    // Dynamic virtual channels (`DRDYNVC`): Display Control (`DISP`) and `AUDIO_PLAYBACK_DVC`
    let needs_disp = cfg.resources.dynamic_resize || cfg.monitor_layout.len() > 1;
    if needs_disp || audio_player.is_some() {
        let mut dvc = DrdynvcClient::new();
        if needs_disp {
            let initial_monitors = cfg.monitor_layout.clone();
            dvc = dvc.with_dynamic_channel(DisplayControlClient::new(move |_caps| {
                if initial_monitors.len() > 1 {
                    if let Some(layout) =
                        crate::monitors::build_display_control_layout(&initial_monitors)
                    {
                        let pdu: DisplayControlPdu = layout.into();
                        return Ok(vec![Box::new(pdu) as DvcMessage]);
                    }
                }
                Ok(Vec::new())
            }));
            info!(
                monitors = cfg.monitor_layout.len(),
                "enabled DISP dynamic display / multi-monitor channel"
            );
        }
        if let Some(player) = audio_player {
            dvc = dvc.with_dynamic_channel(WinAudioPlaybackDvc::with_player(player));
        }
        connector = connector.with_static_channel(dvc);
    }

    // Phase 1: X.224 Connection Request / Confirm
    let should_upgrade = timeout(
        HANDSHAKE_STEP_TIMEOUT,
        connect_begin(&mut framed, &mut connector),
    )
    .await
    .map_err(|_| RdpClientError::Timeout("RDP protocol negotiation".to_owned()))??;

    // Phase 2: Pure-Rust TLS Upgrade (rustls) + Server Certificate Verification (TOFU)
    let (tcp_stream, leftover) = framed.into_inner();
    let tls_result = timeout(HANDSHAKE_STEP_TIMEOUT, upgrade_to_tls(tcp_stream, &cfg.host))
        .await
        .map_err(|_| RdpClientError::Timeout("TLS handshake".to_owned()))??;

    if verify_cert {
        let actual = &tls_result.cert_info.sha256_fingerprint;
        let is_trusted = trusted_fingerprint
            .map(|expected| fingerprint_matches(expected, actual))
            .unwrap_or(false);
        if !is_trusted {
            return Err(RdpClientError::UntrustedCertificate {
                host: cfg.socket_addr(),
                expected_fingerprint: trusted_fingerprint.map(str::to_owned),
                actual_fingerprint: actual.clone(),
            });
        }
    }

    let mut tls_framed = TokioFramed::new_with_leftover(tls_result.stream, leftover);

    let upgraded = mark_as_upgraded(should_upgrade, &mut connector);

    // Phase 3: CredSSP/NLA + Basic Settings + Channel Join + Licensing + Capabilities Exchange
    let mut network_client = DirectNetworkClient;
    let connection_result = timeout(
        HANDSHAKE_STEP_TIMEOUT,
        connect_finalize(
            upgraded,
            &mut tls_framed,
            connector,
            ServerName::new(&cfg.host),
            tls_result.server_public_key,
            Some(&mut network_client),
            None,
        ),
    )
    .await
    .map_err(|_| RdpClientError::Timeout("sign-in / CredSSP authentication".to_owned()))??;

    info!(
        width = connection_result.desktop_size.width,
        height = connection_result.desktop_size.height,
        "RDP session established"
    );

    Ok(ConnectedSession {
        framed: tls_framed,
        result: connection_result,
        connect_rtt_ms,
    })
}
