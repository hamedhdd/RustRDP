use std::net::SocketAddr;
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
use ironrdp::dvc::DvcMessage;
use ironrdp::pdu::gcc::KeyboardType;
use ironrdp::pdu::rdp::capability_sets::{
    client_codecs_capabilities, BitmapCodecs, CaptureFlags, CodecProperty, EntropyBits,
    MajorPlatformType, RemoteFxContainer, RfxCaps, RfxCapset, RfxClientCapsContainer, RfxICap,
    RfxICapFlags,
};
use ironrdp::pdu::rdp::client_info::{PerformanceFlags, TimezoneInfo};
use ironrdp::rdpdr::{NoopRdpdrBackend, Rdpdr};
use ironrdp::rdpsnd::client::{NoopRdpsndBackend, Rdpsnd};
use ironrdp_tokio::{connect_begin, connect_finalize, mark_as_upgraded, TokioFramed};
use tokio::net::{lookup_host, TcpSocket, TcpStream};
use tokio::time::timeout;
use tracing::info;

const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_STEP_TIMEOUT: Duration = Duration::from_secs(20);
const TCP_RECV_BUFFER_BYTES: u32 = 2 * 1024 * 1024;
const TCP_SEND_BUFFER_BYTES: u32 = 512 * 1024;

use crate::audio::{append_audio_diag, AudioPlayer, WinAudioPlaybackDvc, WinAudioRdpsndChannel};
use crate::config::{AudioMode, RdpConfig};
use crate::drive::LocalDriveBackend;
use crate::dvc::{EchoDvc, RdpDvcManager};
use crate::error::{RdpClientError, Result};
use crate::network::DirectNetworkClient;
use crate::telemetry::{session_log, SessionTelemetry};
use crate::tls::{fingerprint_matches, upgrade_to_tls, RdpTlsStream};

/// Connected RDP session transport and negotiated connection metadata.
pub struct ConnectedSession {
    pub framed: TokioFramed<RdpTlsStream>,
    pub result: ConnectionResult,
    /// Measured TCP handshake round-trip time in milliseconds.
    pub connect_rtt_ms: u32,
}

/// Builds explicit client codec capabilities so modern Windows hosts accept
/// RemoteFX video mode (`CARDP_CAPS_CAPTURE_NON_CAC`, `RfxICapFlags::empty()`, `RLGR3` + `RLGR1`)
/// alongside optional QOI/QOIZ codecs instead of falling back to slow `RLE 16-bit` strips.
pub fn build_client_codecs(remotefx: bool) -> BitmapCodecs {
    if !remotefx {
        return client_codecs_capabilities(&["remotefx:off"]).unwrap_or_default();
    }

    let mut codecs = client_codecs_capabilities(&[]).unwrap_or_default();
    for codec in &mut codecs.0 {
        if let CodecProperty::RemoteFx(RemoteFxContainer::ClientContainer(container)) =
            &mut codec.property
        {
            *container = RfxClientCapsContainer {
                capture_flags: CaptureFlags::CARDP_CAPS_CAPTURE_NON_CAC,
                caps_data: RfxCaps(RfxCapset(vec![
                    RfxICap {
                        // Video mode (flags=0x00 per [MS-RDPRFX] 2.2.1.1.1.1.1) for continuous motion.
                        flags: RfxICapFlags::empty(),
                        entropy_bits: EntropyBits::Rlgr3,
                    },
                    RfxICap {
                        flags: RfxICapFlags::empty(),
                        entropy_bits: EntropyBits::Rlgr1,
                    },
                ])),
            };
        }
    }
    codecs
}

/// Builds the IronRDP `Config` from validated `RdpConfig`.
pub fn build_connector_config(cfg: &RdpConfig) -> Config {
    let (enable_tls, enable_credssp) = cfg.security_flags();
    // Per [MS-RDPRFX] / FreeRDP `/rfx`, Windows refuses RemoteFX unless 32-bit color AND
    // Desktop Composition are advertised.
    let color_depth = if cfg.experience.remotefx {
        32
    } else {
        cfg.color_depth.bits()
    };
    let mut performance_flags = cfg.experience.to_performance_flags();
    if cfg.experience.remotefx {
        performance_flags |= PerformanceFlags::ENABLE_DESKTOP_COMPOSITION;
    }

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
        client_build: 19045,
        client_name: "RustRDP".to_owned(),
        keyboard_type: KeyboardType::IbmEnhanced,
        keyboard_subtype: 0,
        keyboard_functional_keys_count: 12,
        keyboard_layout: 0x0409, // US English
        ime_file_name: String::new(),
        bitmap: Some(BitmapConfig {
            lossy_compression: cfg.experience.lossy_compression,
            color_depth,
            codecs: build_client_codecs(cfg.experience.remotefx),
        }),
        dig_product_id: String::new(),
        client_dir: "C:\\Windows\\System32\\mstscax.dll".to_owned(), // Protocol identifier string only
        platform: current_platform(),
        hardware_id: None,
        request_data: None,
        autologon: true,
        enable_audio_playback: cfg.resources.audio_mode == AudioMode::PlayLocal,
        performance_flags,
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

async fn connect_tuned_tcp(addr: &str) -> std::io::Result<TcpStream> {
    let resolved: Vec<SocketAddr> = lookup_host(addr).await?.collect();
    let mut last_err = None;

    for sock_addr in resolved {
        let socket = match sock_addr {
            SocketAddr::V4(_) => TcpSocket::new_v4(),
            SocketAddr::V6(_) => TcpSocket::new_v6(),
        }?;
        // Enlarge OS TCP socket buffers best-effort before handshake so 1080p frames stream smoothly.
        let _ = socket.set_recv_buffer_size(TCP_RECV_BUFFER_BYTES);
        let _ = socket.set_send_buffer_size(TCP_SEND_BUFFER_BYTES);
        match socket.connect(sock_addr).await {
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = Some(err),
        }
    }

    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            "could not resolve target TCP address",
        )
    }))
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
    telemetry: Arc<SessionTelemetry>,
) -> Result<ConnectedSession> {
    let addr = cfg.socket_addr();
    info!(%addr, "connecting TCP socket to RDP server");

    let connect_started = Instant::now();
    let tcp_stream = timeout(TCP_CONNECT_TIMEOUT, connect_tuned_tcp(&addr))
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
    // Per [MS-RDPEFS] Appendix A<1> / Windows UmRdpService, `rdpdr` must ALSO be present so
    // Windows initializes audio redirection even when drive redirection is turned off.
    let audio_player = if cfg.resources.audio_mode == AudioMode::PlayLocal {
        let player = Arc::new(AudioPlayer::spawn_native(Some(Arc::clone(&telemetry))));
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
    } else if audio_player.is_some() {
        let rdpdr = Rdpdr::new(Box::new(NoopRdpdrBackend), "RustRDP".to_owned());
        connector = connector.with_static_channel(rdpdr);
        info!("enabled zero-drive companion RDPDR channel for Windows audio initialization");
    }

    // Dynamic virtual channels (`DRDYNVC` with CapsVersion::V2): ECHO RTT, Display Control & Audio DVC
    let needs_disp = cfg.resources.dynamic_resize || cfg.monitor_layout.len() > 1;
    let mut dvc = RdpDvcManager::new(Arc::clone(&telemetry)).with_dynamic_channel(EchoDvc);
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
        dvc = dvc
            .with_dynamic_channel(WinAudioPlaybackDvc::with_player(player))
            .with_channel_alias("AUDIO_PLAYBACK_LOSSY_DVC", WinAudioPlaybackDvc::CHANNEL_NAME);
    }
    connector = connector.with_static_channel(dvc);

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

    let joined_channels: Vec<String> = connection_result
        .static_channels
        .iter()
        .map(|(type_id, svc)| {
            let name = svc.channel_name();
            let label = name.as_str().unwrap_or("<non-ascii>");
            match connection_result
                .static_channels
                .get_channel_id_by_type_id(type_id)
            {
                Some(id) => format!("{label}#{id}"),
                None => format!("{label}(unassigned)"),
            }
        })
        .collect();
    let channels_line = format!("Joined static channels: [{}]", joined_channels.join(", "));
    session_log(&channels_line);
    if cfg.resources.audio_mode == AudioMode::PlayLocal {
        append_audio_diag(&channels_line);
    }
    telemetry.set_static_channels(joined_channels);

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

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp::core::{decode, encode_vec};
    use ironrdp::pdu::rdp::capability_sets::{CodecId, CODEC_ID_REMOTEFX};

    #[test]
    fn remotefx_capabilities_include_non_cac_video_mode_and_rlgr_entropies() {
        let codecs = build_client_codecs(true);
        let bytes = encode_vec(&codecs).expect("encode codecs");
        let decoded: BitmapCodecs = decode(&bytes).expect("decode codecs");

        let rfx = decoded
            .0
            .iter()
            .find_map(|c| match &c.property {
                CodecProperty::RemoteFx(RemoteFxContainer::ClientContainer(container)) => {
                    Some((c.id, container))
                }
                _ => None,
            })
            .expect("RemoteFX codec entry present");

        assert_eq!(CodecId::from_u8(rfx.0), Some(CODEC_ID_REMOTEFX));
        assert!(rfx
            .1
            .capture_flags
            .contains(CaptureFlags::CARDP_CAPS_CAPTURE_NON_CAC));
        let icaps = &rfx.1.caps_data.0 .0;
        assert_eq!(icaps.len(), 2);
        assert!(icaps.iter().all(|c| c.flags.is_empty()));
        assert!(icaps.iter().any(|c| c.entropy_bits == EntropyBits::Rlgr3));
        assert!(icaps.iter().any(|c| c.entropy_bits == EntropyBits::Rlgr1));
    }

    #[test]
    fn remotefx_enforces_32bpp_and_desktop_composition_even_on_16bit_modem() {
        use crate::config::{BandwidthPreset, ColorDepth, LocalResourcesConfig, SecurityMode};

        let cfg = RdpConfig::build(
            "192.0.2.10",
            3389,
            "alice".to_owned(),
            "secret".to_owned(),
            None,
            1920,
            1080,
            ColorDepth::HighColor16,
            SecurityMode::Auto,
            BandwidthPreset::Modem.experience_defaults(),
            LocalResourcesConfig::default(),
            Vec::new(),
            None,
        )
        .expect("valid config");

        let built = build_connector_config(&cfg);
        assert_eq!(built.bitmap.expect("bitmap").color_depth, 32);
        assert!(built
            .performance_flags
            .contains(PerformanceFlags::ENABLE_DESKTOP_COMPOSITION));
    }
}
