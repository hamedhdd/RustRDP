use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontFamily, FontId, Margin, Pos2, Rect, RichText, Sense,
    Stroke, StrokeKind, TextureHandle,
};
use tokio::sync::mpsc;
use tracing::error;

use crate::artwork::{
    create_pc_card_texture, draw_dots_icon, draw_gear_icon, draw_grid_icon, draw_key_icon,
    draw_list_icon, draw_monitor_icon, draw_plus_icon, draw_search_icon, draw_star_icon,
};
use crate::clipboard::NativeClipboardHost;
use crate::config::{
    AudioMode, BandwidthPreset, CliArgs, ColorDepth, KeyboardHookMode, RdpConfig, SecurityMode,
};
use crate::connector::connect_rdp;
use crate::credentials;
use crate::error::{
    classify_connection_error, ConnectionErrorCategory, ConnectionErrorInfo, RdpClientError, Result,
};
use crate::graphics::{
    list_detected_adapters, restart_current_process, PresentModePreference, RendererPreference,
    RuntimeGraphicsInfo,
};
use crate::monitors::{
    combined_bounds, enumerate_monitors, resolve_selected_monitors, MonitorInfo, MonitorMode,
};
use crate::rdp_file;
use crate::renderer::{SharedFramebuffer, SharedFramebufferSink};
use crate::session::run_active_session;
use crate::session_window::{
    ActiveSessionWindow, SessionEvent, SessionViewportOutcome, SessionWindowStatus,
};
use crate::software_host::DirectBlitTarget;
use crate::storage::{self, PcProfile, ProfileStore, SavedCredentialMeta, SortMode};
use crate::telemetry::SessionTelemetry;
use crate::theme::{
    configure_windows11_theme, ACCENT, ACCENT_TEXT, CARD_BG, CARD_FOOTER, CARD_FOOTER_HOVER,
    CONTROL_BG, CONTROL_HOVER, ERR_BG, ERR_BORDER, ERR_TEXT, LAYER_BG, LIVE_GREEN, MICA_RAIL,
    STROKE_CONTROL, STROKE_STRONG, STROKE_SUBTLE, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY,
};
use crate::updater::{self, ReleaseInfo, UpdateCheckOutcome, UpdateProgress};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavSection {
    Favorites,
    Devices,
    Passwords,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditorTab {
    General,
    Display,
    LocalResources,
    Experience,
}

impl EditorTab {
    fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Display => "Display & Monitors",
            Self::LocalResources => "Local resources",
            Self::Experience => "Experience",
        }
    }
}

/// Modal/overlay state for adding or editing a PC profile.
struct PcEditorState {
    is_new: bool,
    tab: EditorTab,
    profile: PcProfile,
    port_text: String,
    width_text: String,
    height_text: String,
    password_input: String,
    show_password: bool,
    save_password_checked: bool,
    clear_saved_password: bool,
    has_existing_saved_password: bool,
    validation_error: Option<String>,
}

impl Drop for PcEditorState {
    fn drop(&mut self) {
        credentials::zeroize_string(&mut self.password_input);
    }
}

impl PcEditorState {
    fn new_pc() -> Self {
        Self::from_profile(PcProfile::new_default(), true)
    }

    fn edit_pc(profile: PcProfile) -> Self {
        Self::from_profile(profile, false)
    }

    fn from_profile(profile: PcProfile, is_new: bool) -> Self {
        let port_text = profile.port.to_string();
        let width_text = profile.width.to_string();
        let height_text = profile.height.to_string();
        let has_saved = !is_new && profile.has_stored_secret;
        Self {
            is_new,
            tab: EditorTab::General,
            profile,
            port_text,
            width_text,
            height_text,
            password_input: String::new(),
            show_password: false,
            save_password_checked: has_saved,
            clear_saved_password: false,
            has_existing_saved_password: has_saved,
            validation_error: None,
        }
    }

    fn validate_and_finalize(&mut self) -> Option<PcProfile> {
        if self.profile.host.trim().is_empty() {
            self.validation_error = Some("Host or host:port is required".to_owned());
            return None;
        }
        let Ok(port) = self.port_text.trim().parse::<u16>() else {
            self.validation_error = Some("Port must be a number between 1 and 65535".to_owned());
            return None;
        };
        if port == 0 {
            self.validation_error = Some("Port must be between 1 and 65535".to_owned());
            return None;
        }
        let Ok(width) = self.width_text.trim().parse::<u16>() else {
            self.validation_error = Some("Width must be a valid pixel value".to_owned());
            return None;
        };
        let Ok(height) = self.height_text.trim().parse::<u16>() else {
            self.validation_error = Some("Height must be a valid pixel value".to_owned());
            return None;
        };
        if width < 200 || height < 200 {
            self.validation_error = Some("Resolution must be at least 200×200".to_owned());
            return None;
        }

        let mut p = self.profile.clone();
        p.host = p.host.trim().to_owned();
        p.name = p.name.trim().to_owned();
        p.username = p.username.trim().to_owned();
        p.domain = p.domain.trim().to_owned();
        p.port = port;
        p.width = width;
        p.height = height;
        self.validation_error = None;
        Some(p)
    }
}

/// Password prompt dialog shown when clicking a PC card to connect.
struct ConnectPrompt {
    profile: PcProfile,
    username: String,
    password: String,
    show_password: bool,
    remember_password: bool,
    focused_once: bool,
    validation_error: Option<String>,
}

impl Drop for ConnectPrompt {
    fn drop(&mut self) {
        credentials::zeroize_string(&mut self.password);
    }
}

/// Modal state for creating or updating a reusable Password Store entry.
struct CredentialEditorState {
    editing_id: Option<String>,
    label: String,
    username: String,
    domain: String,
    password: String,
    show_password: bool,
    validation_error: Option<String>,
}

impl Drop for CredentialEditorState {
    fn drop(&mut self) {
        credentials::zeroize_string(&mut self.password);
    }
}

#[derive(Clone)]
enum AppUpdateState {
    Idle,
    Checking {
        silent: bool,
    },
    UpToDate {
        checked_version: String,
    },
    Available(ReleaseInfo),
    Installing {
        release: ReleaseInfo,
        downloaded: u64,
        total: Option<u64>,
        stage: String,
    },
    Error(String),
}

/// Main `eframe` application hosting the Windows 11 Fluent 2 Devices gallery
/// and spawning each RDP session inside its own separate native OS window.
pub struct RdpClientApp {
    nav: NavSection,
    store: ProfileStore,
    monitors: Vec<MonitorInfo>,
    search_query: String,
    remote_pcs_expanded: bool,
    editor: Option<PcEditorState>,
    credential_editor: Option<CredentialEditorState>,
    connect_prompt: Option<ConnectPrompt>,
    rdp_import_path: Option<String>,
    banner_error: Option<String>,
    banner_notice: Option<String>,

    update_state: AppUpdateState,
    update_dismissed_tag: Option<String>,
    update_check_rx: Option<std::sync::mpsc::Receiver<std::result::Result<UpdateCheckOutcome, String>>>,
    update_install_rx: Option<std::sync::mpsc::Receiver<UpdateProgress>>,
    startup_update_checked: bool,

    next_session_seq: u64,
    sessions: Vec<Arc<Mutex<ActiveSessionWindow>>>,
    card_texture: Option<TextureHandle>,
    clipboard_host: NativeClipboardHost,

    theme_applied: bool,
    cli_auto_connect: Option<(PcProfile, String)>,
    graphics_info: RuntimeGraphicsInfo,
    direct_blit_mode: bool,
    last_direct_blit_target: Option<DirectBlitTarget>,
}

impl RdpClientApp {
    pub fn new(args: &CliArgs, graphics_info: RuntimeGraphicsInfo) -> Self {
        let mut store = storage::load_profiles();
        let monitors = enumerate_monitors();

        let cli_auto_connect =
            if let (Some(host), Some(username), Some(password)) =
                (&args.host, &args.username, &args.password)
            {
                let mut pc = PcProfile::new_default();
                pc.host = host.clone();
                pc.port = args.port;
                pc.username = username.clone();
                pc.domain = args.domain.clone().unwrap_or_default();
                pc.width = args.width;
                pc.height = args.height;
                pc.security = args.security;
                pc.bandwidth = args.bandwidth;
                pc.experience = args.bandwidth.experience_defaults();
                pc.color_depth = args.bandwidth.recommended_color_depth();
                pc.start_fullscreen = args.fullscreen;
                if !store
                    .profiles
                    .iter()
                    .any(|p| p.host == pc.host && p.port == pc.port)
                {
                    store.profiles.push(pc.clone());
                    storage::save_profiles(&store);
                }
                Some((pc, password.clone()))
            } else {
                None
            };

        Self {
            nav: NavSection::Devices,
            store,
            monitors,
            search_query: String::new(),
            remote_pcs_expanded: true,
            editor: None,
            credential_editor: None,
            connect_prompt: None,
            rdp_import_path: None,
            banner_error: None,
            banner_notice: graphics_info.startup_notice.clone(),
            update_state: AppUpdateState::Idle,
            update_dismissed_tag: None,
            update_check_rx: None,
            update_install_rx: None,
            startup_update_checked: false,
            next_session_seq: 1,
            sessions: Vec::new(),
            card_texture: None,
            clipboard_host: NativeClipboardHost::new(),
            theme_applied: false,
            cli_auto_connect,
            graphics_info,
            direct_blit_mode: false,
            last_direct_blit_target: None,
        }
    }

    pub fn set_direct_blit_mode(&mut self, enabled: bool) {
        self.direct_blit_mode = enabled;
    }

    pub fn take_direct_blit_target(&mut self) -> Option<DirectBlitTarget> {
        self.last_direct_blit_target.take()
    }

    fn start_update_check(&mut self, ctx: &egui::Context, silent: bool) {
        if self.update_check_rx.is_some() || self.update_install_rx.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.update_check_rx = Some(rx);
        self.update_state = AppUpdateState::Checking { silent };
        let wake = ctx.clone();
        std::thread::Builder::new()
            .name("rdp-update-check".to_owned())
            .spawn(move || {
                let res = updater::check_for_updates();
                let _ = tx.send(res);
                wake.request_repaint_of(egui::ViewportId::ROOT);
            })
            .ok();
    }

    fn start_update_install(&mut self, ctx: &egui::Context, release: ReleaseInfo) {
        if self.update_install_rx.is_some() || self.update_check_rx.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.update_install_rx = Some(rx);
        let rel_clone = release.clone();
        let total = (release.asset_size > 0).then_some(release.asset_size);
        self.update_state = AppUpdateState::Installing {
            release,
            downloaded: 0,
            total,
            stage: "Preparing download".to_owned(),
        };
        let wake = ctx.clone();
        std::thread::Builder::new()
            .name("rdp-update-install".to_owned())
            .spawn(move || {
                let tx_prog = tx.clone();
                let wake_prog = wake.clone();
                let res = updater::download_verify_and_stage_install(&rel_clone, move |progress| {
                    let _ = tx_prog.send(progress);
                    wake_prog.request_repaint_of(egui::ViewportId::ROOT);
                });
                match res {
                    Ok(_) => {
                        let _ = tx.send(UpdateProgress::ReadyToRestart {
                            new_version: rel_clone.tag_name.clone(),
                        });
                    }
                    Err(err) => {
                        let _ = tx.send(UpdateProgress::Failed(err));
                    }
                }
                wake.request_repaint_of(egui::ViewportId::ROOT);
            })
            .ok();
    }

    fn poll_updater(&mut self, ctx: &egui::Context) {
        if let Some(rx) = self.update_check_rx.take() {
            match rx.try_recv() {
                Ok(Ok(UpdateCheckOutcome::UpToDate { latest, .. })) => {
                    let silent = matches!(self.update_state, AppUpdateState::Checking { silent: true });
                    if silent {
                        self.update_state = AppUpdateState::Idle;
                    } else {
                        self.update_state = AppUpdateState::UpToDate {
                            checked_version: format!("v{latest}"),
                        };
                    }
                }
                Ok(Ok(UpdateCheckOutcome::UpdateAvailable(rel))) => {
                    self.update_dismissed_tag = None;
                    self.update_state = AppUpdateState::Available(rel);
                }
                Ok(Err(err)) => {
                    let silent = matches!(self.update_state, AppUpdateState::Checking { silent: true });
                    self.update_state = if silent {
                        AppUpdateState::Idle
                    } else {
                        AppUpdateState::Error(err)
                    };
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.update_check_rx = Some(rx);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.update_state = AppUpdateState::Idle;
                }
            }
        }

        if let Some(rx) = self.update_install_rx.take() {
            let mut keep_rx = true;
            loop {
                match rx.try_recv() {
                    Ok(UpdateProgress::Downloading { downloaded, total }) => {
                        if let AppUpdateState::Installing {
                            downloaded: ref mut d,
                            total: ref mut t,
                            stage: ref mut s,
                            ..
                        } = self.update_state
                        {
                            *d = downloaded;
                            if total.is_some() {
                                *t = total;
                            }
                            *s = if let Some(tot) = *t {
                                format!(
                                    "Downloading {:.1} / {:.1} MB",
                                    downloaded as f64 / 1_048_576.0,
                                    tot as f64 / 1_048_576.0
                                )
                            } else {
                                format!("Downloading {:.1} MB", downloaded as f64 / 1_048_576.0)
                            };
                        }
                    }
                    Ok(UpdateProgress::Verifying) => {
                        if let AppUpdateState::Installing { ref mut stage, .. } = self.update_state {
                            *stage = "Verifying SHA-256 and PE signature".to_owned();
                        }
                    }
                    Ok(UpdateProgress::Installing) => {
                        if let AppUpdateState::Installing { ref mut stage, .. } = self.update_state {
                            *stage = "Applying update".to_owned();
                        }
                    }
                    Ok(UpdateProgress::ReadyToRestart { new_version }) => {
                        keep_rx = false;
                        for s in &self.sessions {
                            if let Ok(g) = s.lock() {
                                g.request_disconnect();
                            }
                        }
                        match std::env::current_exe()
                            .and_then(|exe| updater::launch_updated_binary(&exe))
                        {
                            Ok(()) => {
                                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            }
                            Err(err) => {
                                let msg = format!(
                                    "Updated to {new_version}, but automatic relaunch failed: {err}"
                                );
                                self.update_state = AppUpdateState::Error(msg.clone());
                                self.banner_error = Some(msg);
                            }
                        }
                        break;
                    }
                    Ok(UpdateProgress::Failed(err)) => {
                        keep_rx = false;
                        self.update_state = AppUpdateState::Error(err.clone());
                        self.banner_error = Some(format!("Update failed: {err}"));
                        break;
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        keep_rx = false;
                        break;
                    }
                }
            }
            if keep_rx {
                self.update_install_rx = Some(rx);
            }
        }
    }

    fn open_connect_prompt(&mut self, mut pc: PcProfile, notice: Option<String>) {
        if let Some(cred) = pc
            .credential_id
            .as_ref()
            .and_then(|cid| self.store.credentials.iter().find(|c| &c.id == cid))
        {
            pc.username = cred.username.clone();
            pc.domain = cred.domain.clone();
        }
        let username = pc.username.clone();
        self.connect_prompt = Some(ConnectPrompt {
            profile: pc,
            username,
            password: String::new(),
            show_password: false,
            remember_password: false,
            focused_once: false,
            validation_error: notice,
        });
    }

    fn initiate_connect(&mut self, ctx: &egui::Context, mut pc: PcProfile, force_prompt: bool) {
        if !force_prompt {
            if let Some(cred) = pc
                .credential_id
                .as_ref()
                .and_then(|cid| self.store.credentials.iter().find(|c| &c.id == cid))
                .cloned()
            {
                pc.username = cred.username.clone();
                pc.domain = cred.domain.clone();
                match credentials::load_vault_secret(&cred.id) {
                    Ok(Some(secret)) => {
                        self.launch_session_window(ctx, pc, secret);
                        return;
                    }
                    Ok(None) => {
                        self.open_connect_prompt(
                            pc,
                            Some("Saved credential password was not found in Windows Credential Manager.".to_owned()),
                        );
                        return;
                    }
                    Err(err) => {
                        self.open_connect_prompt(pc, Some(err));
                        return;
                    }
                }
            } else if pc.has_stored_secret {
                match credentials::load_profile_secret(&pc.id) {
                    Ok(Some(secret)) => {
                        self.launch_session_window(ctx, pc, secret);
                        return;
                    }
                    Ok(None) => {
                        if let Some(stored) = self.store.profiles.iter_mut().find(|p| p.id == pc.id)
                        {
                            stored.has_stored_secret = false;
                            storage::save_profiles(&self.store);
                        }
                        pc.has_stored_secret = false;
                        self.open_connect_prompt(
                            pc,
                            Some("Saved password was missing from Windows Credential Manager; enter password again.".to_owned()),
                        );
                        return;
                    }
                    Err(err) => {
                        self.open_connect_prompt(pc, Some(err));
                        return;
                    }
                }
            }
        }
        self.open_connect_prompt(pc, None);
    }

    fn launch_session_window(&mut self, ctx: &egui::Context, profile: PcProfile, password: String) {
        self.monitors = enumerate_monitors();
        let target_monitors = resolve_selected_monitors(
            &self.monitors,
            &profile.monitor_mode,
            profile.selected_monitor_index,
        );
        let target_bounds = combined_bounds(&target_monitors);

        let (width, height) =
            if profile.start_fullscreen || profile.fit_monitor || target_monitors.len() > 1 {
                if let Some(b) = target_bounds {
                    (
                        b.width.min(u32::from(u16::MAX)) as u16,
                        b.height.min(u32::from(u16::MAX)) as u16,
                    )
                } else {
                    (profile.width, profile.height)
                }
            } else {
                (profile.width, profile.height)
            };

        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let trusted_fingerprint = if let Some(existing) =
            self.store.profiles.iter_mut().find(|p| p.id == profile.id)
        {
            existing.username = profile.username.clone();
            existing.last_connected_at = Some(now_secs);
            let fp = existing.trusted_cert_fingerprint.clone();
            storage::save_profiles(&self.store);
            fp
        } else {
            profile.trusted_cert_fingerprint.clone()
        };

        let cfg = match RdpConfig::build(
            &profile.host,
            profile.port,
            profile.username.clone(),
            password,
            Some(profile.domain.clone()),
            width,
            height,
            profile.color_depth,
            profile.security,
            profile.experience,
            profile.resources.clone(),
            target_monitors.clone(),
            None,
        ) {
            Ok(c) => c,
            Err(e) => {
                if let Some(prompt) = self.connect_prompt.as_mut() {
                    prompt.validation_error = Some(e.to_string());
                } else {
                    self.banner_error = Some(e.to_string());
                }
                return;
            }
        };

        let active_addr = cfg.socket_addr();
        let desktop_width = cfg.width;
        let desktop_height = cfg.height;
        let dynamic_resize = cfg.resources.dynamic_resize;
        let start_fullscreen = profile.start_fullscreen || target_monitors.len() > 1;
        let display_title = profile.display_title();

        let seq = self.next_session_seq;
        self.next_session_seq += 1;

        let placeholder_fb = SharedFramebuffer::new();
        let (placeholder_cmd_tx, _placeholder_cmd_rx) = mpsc::unbounded_channel();
        let (_placeholder_ev_tx, placeholder_ev_rx) = mpsc::unbounded_channel();
        let initial_telemetry = Arc::new(SessionTelemetry::new(
            cfg.resources.audio_mode == AudioMode::PlayLocal,
            cfg.experience.remotefx,
            cfg.experience.adaptive_gfx,
        ));

        let mut session_window = ActiveSessionWindow::new(
            seq,
            profile.id.clone(),
            display_title,
            active_addr,
            desktop_width,
            desktop_height,
            dynamic_resize,
            target_monitors,
            target_bounds,
            start_fullscreen,
            cfg,
            placeholder_cmd_tx,
            placeholder_fb,
            placeholder_ev_rx,
            initial_telemetry,
        );
        session_window.direct_blit_mode = self.direct_blit_mode;
        session_window.renderer_label = self.graphics_info.active_backend_label.clone();

        match self.spawn_session_worker(ctx, &mut session_window, trusted_fingerprint, seq) {
            Ok(()) => {
                self.connect_prompt = None;
                self.editor = None;
                self.banner_error = None;
                self.sessions.push(Arc::new(Mutex::new(session_window)));
            }
            Err(e) => {
                self.banner_error = Some(format!("failed to start RDP session thread: {e}"));
            }
        }
    }

    fn spawn_session_worker(
        &mut self,
        ctx: &egui::Context,
        session_window: &mut ActiveSessionWindow,
        trusted_fingerprint: Option<String>,
        worker_seq: u64,
    ) -> std::io::Result<()> {
        let cfg = session_window.session_config.clone();
        let addr_for_err = cfg.socket_addr();
        let framebuffer = SharedFramebuffer::new();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (clip_tx, clip_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();

        let (clipboard_factory, clipboard_state) = if cfg.resources.clipboard {
            let (factory, state) = self.clipboard_host.attach_session(clip_tx);
            (Some(factory), Some(state))
        } else {
            (None, None)
        };

        let telemetry = Arc::new(SessionTelemetry::new(
            cfg.resources.audio_mode == AudioMode::PlayLocal,
            cfg.experience.remotefx,
            cfg.experience.adaptive_gfx,
        ));
        session_window.attach_reconnection(
            cmd_tx,
            framebuffer.clone(),
            event_rx,
            Arc::clone(&telemetry),
        );
        let child_viewport_id = session_window.viewport_id;
        let repaint_ctx = ctx.clone();
        let event_ctx = ctx.clone();

        std::thread::Builder::new()
            .name(format!("rdp-session-{worker_seq}"))
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let info = ConnectionErrorInfo::simple(
                            ConnectionErrorCategory::Protocol,
                            "Session startup failed",
                            e.to_string(),
                        );
                        let _ = event_tx.send(SessionEvent::Disconnected(Some(info)));
                        event_ctx.request_repaint_of(child_viewport_id);
                        event_ctx.request_repaint_of(egui::ViewportId::ROOT);
                        return;
                    }
                };

                let inner_event_tx = event_tx.clone();
                let inner_event_ctx = event_ctx.clone();
                let local = tokio::task::LocalSet::new();
                let result = local.block_on(&rt, async move {
                    let notify_redraw: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                        if repaint_ctx.embed_viewports() {
                            repaint_ctx.request_repaint();
                        } else {
                            repaint_ctx.request_repaint_of(child_viewport_id);
                        }
                    });
                    let connected = connect_rdp(
                        &cfg,
                        clipboard_factory,
                        trusted_fingerprint.as_deref(),
                        true,
                        Some(Arc::clone(&framebuffer)),
                        Some(Arc::clone(&notify_redraw)),
                        Arc::clone(&telemetry),
                    )
                    .await?;
                    let _ = inner_event_tx.send(SessionEvent::Connected {
                        rtt_ms: connected.connect_rtt_ms,
                    });
                    inner_event_ctx.request_repaint_of(child_viewport_id);
                    inner_event_ctx.request_repaint_of(egui::ViewportId::ROOT);

                    let sink = Box::new(SharedFramebufferSink::new(
                        framebuffer,
                        cfg.screenshot.clone(),
                        Some(notify_redraw),
                    ));
                    run_active_session(
                        connected,
                        cmd_rx,
                        clip_rx,
                        clipboard_state,
                        sink,
                        telemetry,
                    )
                    .await
                });

                match result {
                    Ok(()) => {
                        let _ = event_tx.send(SessionEvent::Disconnected(None));
                    }
                    Err(RdpClientError::UntrustedCertificate {
                        expected_fingerprint,
                        actual_fingerprint,
                        ..
                    }) => {
                        let _ = event_tx.send(SessionEvent::CertificateUntrusted {
                            expected_fingerprint,
                            actual_fingerprint,
                        });
                    }
                    Err(e) => {
                        error!(error = %e, "RDP session failed");
                        let info = classify_connection_error(&e, &addr_for_err);
                        let _ = event_tx.send(SessionEvent::Disconnected(Some(info)));
                    }
                }
                event_ctx.request_repaint_of(child_viewport_id);
                event_ctx.request_repaint_of(egui::ViewportId::ROOT);
            })?;
        Ok(())
    }

    fn import_rdp_from_path(&mut self, path: &std::path::Path) {
        match rdp_file::import_rdp_file(path) {
            Ok(profile) => {
                let title = profile.display_title();
                self.store.profiles.push(profile);
                storage::save_profiles(&self.store);
                self.banner_error = None;
                self.banner_notice = Some(format!("Imported \"{title}\" from {}", path.display()));
            }
            Err(err) => {
                self.banner_error = Some(format!("Could not import .rdp file: {err}"));
            }
        }
    }

    fn export_profile_to_rdp(&mut self, profile: &PcProfile) {
        let base_dir = std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .map(|p| p.join("Documents").join("RustRDP"))
            .unwrap_or_else(|| PathBuf::from("."));
        let safe_name: String = profile
            .display_title()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let file_path = base_dir.join(format!("{safe_name}.rdp"));
        match rdp_file::export_rdp_file(profile, &file_path) {
            Ok(()) => {
                self.banner_error = None;
                self.banner_notice = Some(format!("Exported .rdp to {}", file_path.display()));
            }
            Err(err) => {
                self.banner_error = Some(format!("Could not export .rdp file: {err}"));
            }
        }
    }

    fn has_active_session(&self, profile_id: &str) -> bool {
        self.sessions.iter().any(|s| {
            s.lock().is_ok_and(|g| {
                g.profile_id == profile_id && matches!(g.status, SessionWindowStatus::Connected)
            })
        })
    }

    fn render_icon_rail(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("windows11_rail")
            .resizable(false)
            .exact_width(68.0)
            .frame(
                egui::Frame::new()
                    .fill(MICA_RAIL)
                    .stroke(Stroke::new(1.0, STROKE_SUBTLE))
                    .inner_margin(Margin::symmetric(6, 12)),
            )
            .show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    if rail_nav_item(
                        ui,
                        "Favorites",
                        self.nav == NavSection::Favorites && self.editor.is_none(),
                        |p, r, active| {
                            draw_star_icon(
                                p,
                                r.center(),
                                7.8,
                                active,
                                if active { ACCENT } else { TEXT_SECONDARY },
                            )
                        },
                    ) {
                        self.nav = NavSection::Favorites;
                        self.editor = None;
                    }

                    ui.add_space(4.0);

                    if rail_nav_item(
                        ui,
                        "Devices",
                        self.nav == NavSection::Devices && self.editor.is_none(),
                        |p, r, active| {
                            draw_monitor_icon(
                                p,
                                r,
                                if active { ACCENT } else { TEXT_SECONDARY },
                                active,
                            )
                        },
                    ) {
                        self.nav = NavSection::Devices;
                        self.editor = None;
                    }

                    ui.add_space(4.0);

                    if rail_nav_item(
                        ui,
                        "Passwords",
                        self.nav == NavSection::Passwords && self.editor.is_none(),
                        |p, r, active| {
                            draw_key_icon(
                                p,
                                r,
                                if active { ACCENT } else { TEXT_SECONDARY },
                            )
                        },
                    ) {
                        self.nav = NavSection::Passwords;
                        self.editor = None;
                    }

                    ui.add_space(8.0);
                    let (sep_rect, _) =
                        ui.allocate_exact_size(egui::vec2(36.0, 1.0), Sense::hover());
                    ui.painter()
                        .rect_filled(sep_rect, CornerRadius::ZERO, STROKE_CONTROL);
                    ui.add_space(8.0);

                    let adding = self.editor.as_ref().is_some_and(|e| e.is_new);
                    if rail_nav_item(ui, "Add", adding, |p, r, active| {
                        draw_plus_icon(p, r, if active { ACCENT } else { TEXT_SECONDARY })
                    }) {
                        self.monitors = enumerate_monitors();
                        self.editor = Some(PcEditorState::new_pc());
                    }
                });

                ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
                    let update_badge = matches!(self.update_state, AppUpdateState::Available(_));
                    if rail_nav_item(
                        ui,
                        "Settings",
                        self.nav == NavSection::Settings && self.editor.is_none(),
                        |p, r, active| {
                            draw_gear_icon(p, r, if active { ACCENT } else { TEXT_SECONDARY });
                            if update_badge {
                                p.circle_filled(
                                    Pos2::new(r.right() - 1.0, r.top() + 1.0),
                                    3.2,
                                    ACCENT,
                                );
                            }
                        },
                    ) {
                        self.monitors = enumerate_monitors();
                        self.nav = NavSection::Settings;
                        self.editor = None;
                    }
                });
            });
    }

    fn render_gallery_shell(&mut self, ctx: &egui::Context) {
        if self.card_texture.is_none() {
            self.card_texture = Some(create_pc_card_texture(ctx));
        }

        self.render_icon_rail(ctx);

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(LAYER_BG).inner_margin(Margin::same(28)))
            .show(ctx, |ui| {
                if let Some(ref err) = self.banner_error.clone() {
                    egui::Frame::new()
                        .fill(ERR_BG)
                        .stroke(Stroke::new(1.0, ERR_BORDER))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(14, 10))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(err).size(13.0).color(ERR_TEXT));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.button("Dismiss").clicked() {
                                            self.banner_error = None;
                                        }
                                    },
                                );
                            });
                        });
                    ui.add_space(16.0);
                }

                // Quiet update availability / installation banner (never shown if dismissed or offline)
                match self.update_state.clone() {
                    AppUpdateState::Available(rel)
                        if self.update_dismissed_tag.as_deref() != Some(&rel.tag_name) =>
                    {
                        egui::Frame::new()
                            .fill(CARD_BG)
                            .stroke(Stroke::new(1.0, STROKE_CONTROL))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(Margin::symmetric(14, 10))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    let (dot_r, _) = ui.allocate_exact_size(
                                        egui::vec2(10.0, 10.0),
                                        Sense::hover(),
                                    );
                                    ui.painter().circle_filled(dot_r.center(), 4.0, ACCENT);
                                    ui.label(
                                        RichText::new(format!(
                                            "RustRDP {} is available",
                                            rel.tag_name
                                        ))
                                        .size(13.0)
                                        .color(TEXT_PRIMARY),
                                    );
                                    ui.label(
                                        RichText::new(format!(
                                            "(current v{})",
                                            updater::CURRENT_VERSION
                                        ))
                                        .size(12.0)
                                        .color(TEXT_MUTED),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui.button("Dismiss").clicked() {
                                                self.update_dismissed_tag =
                                                    Some(rel.tag_name.clone());
                                            }
                                            if ui.button("Details").clicked() {
                                                self.nav = NavSection::Settings;
                                                self.editor = None;
                                            }
                                            let install_btn = egui::Button::new(
                                                RichText::new("Update & restart")
                                                    .size(12.5)
                                                    .color(ACCENT_TEXT),
                                            )
                                            .fill(ACCENT)
                                            .stroke(Stroke::NONE)
                                            .corner_radius(CornerRadius::same(4));
                                            if ui.add(install_btn).clicked() {
                                                self.start_update_install(ctx, rel);
                                            }
                                        },
                                    );
                                });
                            });
                        ui.add_space(16.0);
                    }
                    AppUpdateState::Installing {
                        release,
                        downloaded,
                        total,
                        stage,
                    } => {
                        egui::Frame::new()
                            .fill(CARD_BG)
                            .stroke(Stroke::new(1.0, STROKE_CONTROL))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(Margin::symmetric(14, 10))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(format!(
                                            "Updating to {} — {}",
                                            release.tag_name, stage
                                        ))
                                        .size(13.0)
                                        .color(TEXT_PRIMARY),
                                    );
                                    if let Some(tot) = total {
                                        if tot > 0 {
                                            let frac = (downloaded as f32 / tot as f32).clamp(0.0, 1.0);
                                            ui.add_space(8.0);
                                            ui.add_sized(
                                                [160.0, 12.0],
                                                egui::ProgressBar::new(frac).desired_height(6.0),
                                            );
                                        }
                                    }
                                });
                            });
                        ui.add_space(16.0);
                    }
                    _ => {}
                }

                if self.editor.is_some() {
                    self.render_pc_editor(ctx, ui);
                } else {
                    match self.nav {
                        NavSection::Devices | NavSection::Favorites => {
                            self.render_devices_gallery(ctx, ui);
                        }
                        NavSection::Passwords => {
                            self.render_passwords_page(ui);
                        }
                        NavSection::Settings => {
                            self.render_settings_page(ctx, ui);
                        }
                    }
                }
            });

        self.render_connect_password_modal(ctx);
        self.render_credential_editor_modal(ctx);
    }

    fn render_devices_gallery(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let is_favorites = self.nav == NavSection::Favorites;

        // Top header row: Title on left, Fluent 2 Search box on right
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(if is_favorites { "Favorites" } else { "Devices" })
                    .size(28.0)
                    .strong()
                    .color(TEXT_PRIMARY),
            );

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                egui::Frame::new()
                    .fill(CONTROL_BG)
                    .stroke(Stroke::new(1.0, STROKE_CONTROL))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::symmetric(10, 5))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let (icon_rect, _) =
                                ui.allocate_exact_size(egui::vec2(14.0, 14.0), Sense::hover());
                            draw_search_icon(ui.painter(), icon_rect, TEXT_MUTED);
                            ui.add(
                                egui::TextEdit::singleline(&mut self.search_query)
                                    .frame(false)
                                    .desired_width(220.0)
                                    .hint_text("Search"),
                            );
                        });
                    });
            });
        });

        ui.add_space(16.0);

        // Second toolbar row
        ui.horizontal(|ui| {
            let expand_label = if self.remote_pcs_expanded {
                "v  Remote PCs"
            } else {
                ">  Remote PCs"
            };
            if ui
                .add(
                    egui::Button::new(RichText::new(expand_label).size(13.5).color(TEXT_PRIMARY))
                        .fill(Color32::TRANSPARENT)
                        .stroke(Stroke::NONE),
                )
                .clicked()
            {
                self.remote_pcs_expanded = !self.remote_pcs_expanded;
            }

            if !self.sessions.is_empty() {
                ui.add_space(8.0);
                egui::Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(108, 203, 95, 28))
                    .stroke(Stroke::new(1.0, Color32::from_rgba_unmultiplied(108, 203, 95, 90)))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::symmetric(8, 2))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(format!("{} active window(s)", self.sessions.len()))
                                .size(11.5)
                                .color(LIVE_GREEN),
                        );
                    });
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (grid_rect, grid_resp) =
                    ui.allocate_exact_size(egui::vec2(28.0, 28.0), Sense::click());
                if grid_resp.hovered() {
                    ui.painter()
                        .rect_filled(grid_rect, CornerRadius::same(4), CONTROL_HOVER);
                }
                draw_grid_icon(
                    ui.painter(),
                    grid_rect.shrink(6.0),
                    if self.store.grid_view {
                        ACCENT
                    } else {
                        TEXT_SECONDARY
                    },
                );
                if grid_resp.clicked() && !self.store.grid_view {
                    self.store.grid_view = true;
                    storage::save_profiles(&self.store);
                }

                let (list_rect, list_resp) =
                    ui.allocate_exact_size(egui::vec2(28.0, 28.0), Sense::click());
                if list_resp.hovered() {
                    ui.painter()
                        .rect_filled(list_rect, CornerRadius::same(4), CONTROL_HOVER);
                }
                draw_list_icon(
                    ui.painter(),
                    list_rect.shrink(6.0),
                    if !self.store.grid_view {
                        ACCENT
                    } else {
                        TEXT_SECONDARY
                    },
                );
                if list_resp.clicked() && self.store.grid_view {
                    self.store.grid_view = false;
                    storage::save_profiles(&self.store);
                }

                let (div_rect, _) = ui.allocate_exact_size(egui::vec2(8.0, 16.0), Sense::hover());
                ui.painter().line_segment(
                    [
                        Pos2::new(div_rect.center().x, div_rect.top()),
                        Pos2::new(div_rect.center().x, div_rect.bottom()),
                    ],
                    Stroke::new(1.0, STROKE_CONTROL),
                );

                let sort_label = format!("{} v", self.store.sort_mode.label());
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new(sort_label).size(12.5).color(TEXT_SECONDARY),
                        )
                        .fill(Color32::TRANSPARENT)
                        .stroke(Stroke::NONE),
                    )
                    .on_hover_text("Cycle sort order: A–Z, Z–A, Recent")
                    .clicked()
                {
                    self.store.sort_mode = self.store.sort_mode.next();
                    storage::save_profiles(&self.store);
                }

                ui.add_space(6.0);
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("Import .rdp").size(12.0).color(TEXT_SECONDARY),
                        )
                        .fill(CONTROL_BG)
                        .stroke(Stroke::new(1.0, STROKE_CONTROL))
                        .corner_radius(CornerRadius::same(4)),
                    )
                    .on_hover_text("Import a Windows .rdp file (or drag and drop .rdp files anywhere on this window)")
                    .clicked()
                {
                    self.rdp_import_path = Some(String::new());
                }
            });
        });

        if let Some(notice) = self.banner_notice.clone() {
            ui.add_space(8.0);
            egui::Frame::new()
                .fill(Color32::from_rgba_unmultiplied(96, 205, 255, 22))
                .stroke(Stroke::new(1.0, Color32::from_rgba_unmultiplied(96, 205, 255, 90)))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::symmetric(12, 6))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(notice).size(12.5).color(TEXT_PRIMARY));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("Dismiss").clicked() {
                                self.banner_notice = None;
                            }
                        });
                    });
                });
        }

        ui.add_space(12.0);

        if !self.remote_pcs_expanded {
            return;
        }

        let query = self.search_query.trim().to_lowercase();
        let mut visible: Vec<PcProfile> = self
            .store
            .profiles
            .iter()
            .filter(|p| !is_favorites || p.favorite)
            .filter(|p| {
                query.is_empty()
                    || p.display_title().to_lowercase().contains(&query)
                    || p.host.to_lowercase().contains(&query)
                    || p.username.to_lowercase().contains(&query)
            })
            .cloned()
            .collect();

        visible.sort_by(|a, b| match self.store.sort_mode {
            SortMode::NameAsc => a
                .display_title()
                .to_lowercase()
                .cmp(&b.display_title().to_lowercase()),
            SortMode::NameDesc => b
                .display_title()
                .to_lowercase()
                .cmp(&a.display_title().to_lowercase()),
            SortMode::Recent => b
                .last_connected_at
                .unwrap_or(0)
                .cmp(&a.last_connected_at.unwrap_or(0))
                .then_with(|| {
                    a.display_title()
                        .to_lowercase()
                        .cmp(&b.display_title().to_lowercase())
                }),
        });

        if visible.is_empty() {
            ui.add_space(48.0);
            ui.vertical_centered(|ui| {
                let empty_msg = if is_favorites {
                    "No favorite PCs yet"
                } else if !query.is_empty() {
                    "No PCs match your search"
                } else {
                    "No remote PCs added yet"
                };
                ui.label(RichText::new(empty_msg).size(15.0).color(TEXT_SECONDARY));
                ui.add_space(12.0);
                if !is_favorites && query.is_empty() {
                    let add_btn = egui::Button::new(
                        RichText::new("Add a PC").size(13.5).color(ACCENT_TEXT),
                    )
                    .fill(ACCENT)
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(4))
                    .min_size(egui::vec2(124.0, 34.0));
                    if ui.add(add_btn).clicked() {
                        self.monitors = enumerate_monitors();
                        self.editor = Some(PcEditorState::new_pc());
                    }
                }
            });
            return;
        }

        enum CardAction {
            Connect(PcProfile),
            ConnectPrompt(PcProfile),
            FocusSession(String),
            DisconnectSession(String),
            ToggleFavorite(String),
            Edit(PcProfile),
            Duplicate(PcProfile),
            ExportRdp(PcProfile),
            ForgetPassword(String),
            Delete(String),
        }
        let mut action: Option<CardAction> = None;

        egui::ScrollArea::vertical().show(ui, |ui| {
            if self.store.grid_view {
                let avail_w = ui.available_width();
                let gap = 16.0;
                let cols = if avail_w >= 860.0 {
                    3
                } else if avail_w >= 540.0 {
                    2
                } else {
                    1
                };
                let card_w = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32).floor();
                let art_h = (card_w * 0.50).clamp(132.0, 176.0);
                let footer_h = 46.0;
                let card_h = art_h + footer_h;

                for chunk in visible.chunks(cols) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for pc in chunk {
                            let is_open = self.has_active_session(&pc.id);
                            let (card_rect, card_resp) =
                                ui.allocate_exact_size(egui::vec2(card_w, card_h), Sense::click());

                            let hovered = card_resp.hovered();
                            let border_color = if hovered {
                                STROKE_STRONG
                            } else {
                                STROKE_SUBTLE
                            };

                            ui.painter()
                                .rect_filled(card_rect, CornerRadius::same(8), CARD_BG);

                            let art_rect =
                                Rect::from_min_size(card_rect.min, egui::vec2(card_w, art_h));
                            if let Some(ref tex) = self.card_texture {
                                ui.painter().image(
                                    tex.id(),
                                    art_rect,
                                    Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                                    Color32::WHITE,
                                );
                            }

                            // Top-left status / multi-monitor badge
                            let mut badge_x = art_rect.left() + 10.0;
                            if is_open {
                                let badge_rect = Rect::from_min_size(
                                    Pos2::new(badge_x, art_rect.top() + 10.0),
                                    egui::vec2(82.0, 22.0),
                                );
                                ui.painter().rect_filled(
                                    badge_rect,
                                    CornerRadius::same(4),
                                    Color32::from_rgba_unmultiplied(16, 26, 20, 215),
                                );
                                ui.painter().circle_filled(
                                    Pos2::new(badge_rect.left() + 10.0, badge_rect.center().y),
                                    3.5,
                                    LIVE_GREEN,
                                );
                                ui.painter().text(
                                    Pos2::new(badge_rect.left() + 18.0, badge_rect.center().y),
                                    Align2::LEFT_CENTER,
                                    "Connected",
                                    FontId::proportional(11.0),
                                    LIVE_GREEN,
                                );
                                badge_x += 88.0;
                            }

                            if matches!(
                                pc.monitor_mode,
                                MonitorMode::AllMonitors | MonitorMode::Selected(_)
                            ) {
                                let badge_rect = Rect::from_min_size(
                                    Pos2::new(badge_x, art_rect.top() + 10.0),
                                    egui::vec2(84.0, 22.0),
                                );
                                ui.painter().rect_filled(
                                    badge_rect,
                                    CornerRadius::same(4),
                                    Color32::from_rgba_unmultiplied(14, 18, 28, 205),
                                );
                                ui.painter().text(
                                    badge_rect.center(),
                                    Align2::CENTER_CENTER,
                                    "Multi-monitor",
                                    FontId::proportional(11.0),
                                    TEXT_PRIMARY,
                                );
                            }

                            // Top-right favorite star
                            let star_rect = Rect::from_center_size(
                                Pos2::new(art_rect.right() - 22.0, art_rect.top() + 20.0),
                                egui::vec2(26.0, 26.0),
                            );
                            let star_id = ui.id().with(("star", &pc.id));
                            let star_resp = ui.interact(star_rect, star_id, Sense::click());
                            if pc.favorite || hovered || star_resp.hovered() {
                                draw_star_icon(
                                    ui.painter(),
                                    star_rect.center(),
                                    7.5,
                                    pc.favorite,
                                    Color32::WHITE,
                                );
                            }
                            if star_resp.clicked() {
                                action = Some(CardAction::ToggleFavorite(pc.id.clone()));
                            }

                            // Bottom frosted Fluent footer
                            let footer_rect = Rect::from_min_size(
                                Pos2::new(card_rect.left(), art_rect.bottom()),
                                egui::vec2(card_w, footer_h),
                            );
                            ui.painter().rect_filled(
                                footer_rect,
                                CornerRadius {
                                    nw: 0,
                                    ne: 0,
                                    sw: 8,
                                    se: 8,
                                },
                                if hovered {
                                    CARD_FOOTER_HOVER
                                } else {
                                    CARD_FOOTER
                                },
                            );

                            ui.painter().text(
                                Pos2::new(footer_rect.left() + 14.0, footer_rect.center().y),
                                Align2::LEFT_CENTER,
                                pc.display_title(),
                                FontId::proportional(13.5),
                                TEXT_PRIMARY,
                            );

                            // Bottom-right `...` flyout menu
                            let dots_rect = Rect::from_center_size(
                                Pos2::new(footer_rect.right() - 22.0, footer_rect.center().y),
                                egui::vec2(28.0, 28.0),
                            );
                            let dots_id = ui.id().with(("dots", &pc.id));
                            let dots_resp = ui.interact(dots_rect, dots_id, Sense::click());
                            if dots_resp.hovered() {
                                ui.painter().rect_filled(
                                    dots_rect,
                                    CornerRadius::same(4),
                                    CONTROL_HOVER,
                                );
                            }
                            draw_dots_icon(ui.painter(), dots_rect, TEXT_SECONDARY);

                            let popup_id = ui.id().with(("menu", &pc.id));
                            egui::Popup::menu(&dots_resp)
                                .id(popup_id)
                                .close_behavior(egui::PopupCloseBehavior::CloseOnClick)
                                .show(|ui| {
                                    ui.set_min_width(148.0);
                                    if is_open {
                                        if ui.button("Focus window").clicked() {
                                            action = Some(CardAction::FocusSession(pc.id.clone()));
                                        }
                                        if ui.button("Open new window").clicked() {
                                            action = Some(CardAction::Connect(pc.clone()));
                                        }
                                        if ui
                                            .button(RichText::new("Disconnect").color(ERR_TEXT))
                                            .clicked()
                                        {
                                            action =
                                                Some(CardAction::DisconnectSession(pc.id.clone()));
                                        }
                                        ui.separator();
                                    } else if ui.button("Connect").clicked() {
                                        action = Some(CardAction::Connect(pc.clone()));
                                    }
                                    if pc.has_stored_secret || pc.credential_id.is_some() {
                                        if ui.button("Connect with prompt").clicked() {
                                            action = Some(CardAction::ConnectPrompt(pc.clone()));
                                        }
                                    }
                                    if ui.button("Edit").clicked() {
                                        action = Some(CardAction::Edit(pc.clone()));
                                    }
                                    if ui.button("Duplicate").clicked() {
                                        action = Some(CardAction::Duplicate(pc.clone()));
                                    }
                                    if ui.button("Export .rdp").clicked() {
                                        action = Some(CardAction::ExportRdp(pc.clone()));
                                    }
                                    let fav_lbl = if pc.favorite {
                                        "Remove favorite"
                                    } else {
                                        "Add to favorites"
                                    };
                                    if ui.button(fav_lbl).clicked() {
                                        action = Some(CardAction::ToggleFavorite(pc.id.clone()));
                                    }
                                    if pc.has_stored_secret {
                                        if ui.button("Forget saved password").clicked() {
                                            action = Some(CardAction::ForgetPassword(pc.id.clone()));
                                        }
                                    }
                                    ui.separator();
                                    if ui
                                        .button(RichText::new("Delete").color(ERR_TEXT))
                                        .clicked()
                                    {
                                        action = Some(CardAction::Delete(pc.id.clone()));
                                    }
                                });

                            ui.painter().rect_stroke(
                                card_rect,
                                CornerRadius::same(8),
                                Stroke::new(1.0, border_color),
                                StrokeKind::Inside,
                            );

                            if card_resp.clicked() && !star_resp.clicked() && !dots_resp.clicked() {
                                if is_open {
                                    action = Some(CardAction::FocusSession(pc.id.clone()));
                                } else {
                                    action = Some(CardAction::Connect(pc.clone()));
                                }
                            }
                        }
                    });
                    ui.add_space(gap);
                }
            } else {
                for pc in &visible {
                    let is_open = self.has_active_session(&pc.id);
                    egui::Frame::new()
                        .fill(CARD_BG)
                        .stroke(Stroke::new(1.0, STROKE_SUBTLE))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(14, 10))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let (icon_r, _) =
                                    ui.allocate_exact_size(egui::vec2(18.0, 18.0), Sense::hover());
                                draw_monitor_icon(
                                    ui.painter(),
                                    icon_r,
                                    if is_open { LIVE_GREEN } else { ACCENT },
                                    false,
                                );
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(pc.display_title())
                                        .size(13.5)
                                        .color(TEXT_PRIMARY),
                                );
                                if !pc.username.is_empty() {
                                    ui.label(
                                        RichText::new(format!("({})", pc.username))
                                            .size(12.0)
                                            .color(TEXT_MUTED),
                                    );
                                }

                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui
                                            .button(RichText::new("Delete").color(ERR_TEXT))
                                            .clicked()
                                        {
                                            action = Some(CardAction::Delete(pc.id.clone()));
                                        }
                                        if ui.button("Edit").clicked() {
                                            action = Some(CardAction::Edit(pc.clone()));
                                        }
                                        if is_open {
                                            if ui.button("Focus").clicked() {
                                                action =
                                                    Some(CardAction::FocusSession(pc.id.clone()));
                                            }
                                        } else if ui.button("Connect").clicked() {
                                            action = Some(CardAction::Connect(pc.clone()));
                                        }
                                    },
                                );
                            });
                        });
                    ui.add_space(6.0);
                }
            }
        });

        if let Some(act) = action {
            match act {
                CardAction::Connect(pc) => {
                    self.initiate_connect(ctx, pc, false);
                }
                CardAction::ConnectPrompt(pc) => {
                    self.initiate_connect(ctx, pc, true);
                }
                CardAction::FocusSession(profile_id) => {
                    if let Some(s) = self
                        .sessions
                        .iter()
                        .find(|s| s.lock().is_ok_and(|g| g.profile_id == profile_id))
                    {
                        if let Ok(g) = s.lock() {
                            g.focus(ctx);
                        }
                    }
                }
                CardAction::DisconnectSession(profile_id) => {
                    let embedded = ctx.embed_viewports();
                    self.sessions.retain(|s| {
                        let Ok(mut g) = s.lock() else {
                            return false;
                        };
                        if g.profile_id == profile_id {
                            g.request_disconnect();
                            if embedded {
                                g.exit_fullscreen_if_needed(ctx);
                            }
                            // Dropping from `self.sessions` omits this viewport from ROOT's
                            // `viewport_output`, so eframe's `remove_viewports_not_in` closes the window.
                            false
                        } else {
                            true
                        }
                    });
                }
                CardAction::ToggleFavorite(id) => {
                    if let Some(p) = self.store.profiles.iter_mut().find(|p| p.id == id) {
                        p.favorite = !p.favorite;
                        storage::save_profiles(&self.store);
                    }
                }
                CardAction::Edit(pc) => {
                    self.monitors = enumerate_monitors();
                    self.editor = Some(PcEditorState::edit_pc(pc));
                }
                CardAction::Duplicate(mut pc) => {
                    let fresh = PcProfile::new_default();
                    pc.id = fresh.id;
                    pc.has_stored_secret = false;
                    if !pc.name.is_empty() {
                        pc.name = format!("{} (Copy)", pc.name);
                    }
                    self.store.profiles.push(pc);
                    storage::save_profiles(&self.store);
                }
                CardAction::ExportRdp(pc) => {
                    self.export_profile_to_rdp(&pc);
                }
                CardAction::ForgetPassword(id) => {
                    if let Err(err) = credentials::delete_profile_secret(&id) {
                        self.banner_error = Some(err);
                    } else if let Some(p) = self.store.profiles.iter_mut().find(|p| p.id == id) {
                        p.has_stored_secret = false;
                        storage::save_profiles(&self.store);
                        self.banner_notice =
                            Some("Removed saved password from Windows Credential Manager.".to_owned());
                    }
                }
                CardAction::Delete(id) => {
                    let _ = credentials::delete_profile_secret(&id);
                    self.store.profiles.retain(|p| p.id != id);
                    storage::save_profiles(&self.store);
                }
            }
        }
    }

    fn render_pc_editor(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let monitors = self.monitors.clone();
        let store_creds = self.store.credentials.clone();
        let Some(editor) = self.editor.as_mut() else {
            return;
        };

        let mut close_editor = false;
        let mut save_and_connect: Option<PcProfile> = None;
        let mut save_only: Option<PcProfile> = None;

        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.set_max_width(680.0);

            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(if editor.is_new { "Add PC" } else { "Edit PC" })
                        .size(24.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Back to Devices").clicked() {
                        close_editor = true;
                    }
                });
            });
            ui.add_space(12.0);

            // Windows 11 Pivot-style horizontal tabs
            ui.horizontal(|ui| {
                for tab in [
                    EditorTab::General,
                    EditorTab::Display,
                    EditorTab::LocalResources,
                    EditorTab::Experience,
                ] {
                    let active = editor.tab == tab;
                    let (rect, resp) =
                        ui.allocate_exact_size(egui::vec2(132.0, 34.0), Sense::click());
                    if resp.hovered() && !active {
                        ui.painter()
                            .rect_filled(rect, CornerRadius::same(4), CONTROL_BG);
                    }
                    ui.painter().text(
                        rect.center(),
                        Align2::CENTER_CENTER,
                        tab.label(),
                        FontId::proportional(13.5),
                        if active { TEXT_PRIMARY } else { TEXT_SECONDARY },
                    );
                    if active {
                        let underline = Rect::from_min_size(
                            Pos2::new(rect.left() + 18.0, rect.bottom() - 2.5),
                            egui::vec2(rect.width() - 36.0, 2.5),
                        );
                        ui.painter()
                            .rect_filled(underline, CornerRadius::same(2), ACCENT);
                    }
                    if resp.clicked() {
                        editor.tab = tab;
                    }
                }
            });

            ui.add_space(16.0);

            if let Some(ref err) = editor.validation_error {
                egui::Frame::new()
                    .fill(ERR_BG)
                    .stroke(Stroke::new(1.0, ERR_BORDER))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(RichText::new(err).size(13.0).color(ERR_TEXT));
                    });
                ui.add_space(12.0);
            }

            match editor.tab {
                EditorTab::General => {
                    draw_fluent_card(ui, "PC connection", |ui| {
                        ui.label(
                            RichText::new("Friendly name (optional)")
                                .size(12.0)
                                .color(TEXT_SECONDARY),
                        );
                        ui.add_space(4.0);
                        ui.add_sized(
                            [480.0, 32.0],
                            egui::TextEdit::singleline(&mut editor.profile.name)
                                .hint_text("e.g. Office Workstation")
                                .margin(egui::vec2(10.0, 6.0)),
                        );

                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.label(
                                    RichText::new("PC name (host or host:port)")
                                        .size(12.0)
                                        .color(TEXT_SECONDARY),
                                );
                                ui.add_space(4.0);
                                ui.add_sized(
                                    [368.0, 32.0],
                                    egui::TextEdit::singleline(&mut editor.profile.host)
                                        .hint_text("rdp.example.com or 192.0.2.10:3389")
                                        .margin(egui::vec2(10.0, 6.0)),
                                );
                            });
                            ui.add_space(12.0);
                            ui.vertical(|ui| {
                                ui.label(RichText::new("Port").size(12.0).color(TEXT_SECONDARY));
                                ui.add_space(4.0);
                                ui.add_sized(
                                    [100.0, 32.0],
                                    egui::TextEdit::singleline(&mut editor.port_text)
                                        .font(FontId::new(13.0, FontFamily::Monospace))
                                        .hint_text("3389")
                                        .margin(egui::vec2(10.0, 6.0)),
                                );
                            });
                        });

                        ui.add_space(12.0);
                        ui.label(
                            RichText::new("Credential source")
                                .size(12.0)
                                .color(TEXT_SECONDARY),
                        );
                        ui.add_space(4.0);
                        let linked_cred = editor
                            .profile
                            .credential_id
                            .as_ref()
                            .and_then(|cid| store_creds.iter().find(|c| &c.id == cid))
                            .cloned();
                        let selected_cred_text = linked_cred
                            .as_ref()
                            .map(|c| format!("{} ({})", c.label, c.display_account()))
                            .unwrap_or_else(|| "PC credentials (manual / per-PC)".to_owned());
                        egui::ComboBox::from_id_salt("editor_credential_source")
                            .width(480.0)
                            .selected_text(selected_cred_text)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut editor.profile.credential_id,
                                    None,
                                    "PC credentials (manual / per-PC)",
                                );
                                for cred in &store_creds {
                                    ui.selectable_value(
                                        &mut editor.profile.credential_id,
                                        Some(cred.id.clone()),
                                        format!("{} ({})", cred.label, cred.display_account()),
                                    );
                                }
                            });

                        if let Some(ref cred) = linked_cred {
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new(format!(
                                    "Uses Password Store account '{}' from Windows Credential Manager.",
                                    cred.display_account()
                                ))
                                .size(12.0)
                                .color(TEXT_MUTED),
                            );
                        } else {
                            if editor.profile.credential_id.is_some() {
                                editor.profile.credential_id = None;
                            }
                            ui.add_space(12.0);
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    ui.label(
                                        RichText::new("Username")
                                            .size(12.0)
                                            .color(TEXT_SECONDARY),
                                    );
                                    ui.add_space(4.0);
                                    ui.add_sized(
                                        [234.0, 32.0],
                                        egui::TextEdit::singleline(&mut editor.profile.username)
                                            .hint_text("Administrator")
                                            .margin(egui::vec2(10.0, 6.0)),
                                    );
                                });
                                ui.add_space(12.0);
                                ui.vertical(|ui| {
                                    ui.label(
                                        RichText::new("Domain (optional)")
                                            .size(12.0)
                                            .color(TEXT_SECONDARY),
                                    );
                                    ui.add_space(4.0);
                                    ui.add_sized(
                                        [234.0, 32.0],
                                        egui::TextEdit::singleline(&mut editor.profile.domain)
                                            .hint_text("Optional")
                                            .margin(egui::vec2(10.0, 6.0)),
                                    );
                                });
                            });

                            if credentials::is_supported() {
                                ui.add_space(12.0);
                                if editor.has_existing_saved_password
                                    && !editor.clear_saved_password
                                {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(
                                                "Password stored securely in Windows Credential Manager",
                                            )
                                            .size(12.0)
                                            .color(LIVE_GREEN),
                                        );
                                        if ui.button("Forget password").clicked() {
                                            editor.clear_saved_password = true;
                                            editor.save_password_checked = false;
                                            credentials::zeroize_string(&mut editor.password_input);
                                        }
                                    });
                                    ui.add_space(6.0);
                                }

                                ui.label(
                                    RichText::new(if editor.has_existing_saved_password
                                        && !editor.clear_saved_password
                                    {
                                        "Replace password (optional)"
                                    } else {
                                        "Password (optional)"
                                    })
                                    .size(12.0)
                                    .color(TEXT_SECONDARY),
                                );
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    ui.add_sized(
                                        [408.0, 32.0],
                                        egui::TextEdit::singleline(&mut editor.password_input)
                                            .password(!editor.show_password)
                                            .hint_text(if editor.has_existing_saved_password
                                                && !editor.clear_saved_password
                                            {
                                                "Leave blank to keep existing saved password"
                                            } else {
                                                "Leave blank to prompt at connect"
                                            })
                                            .margin(egui::vec2(10.0, 6.0)),
                                    );
                                    let lbl = if editor.show_password { "Hide" } else { "Show" };
                                    if ui
                                        .add_sized([64.0, 32.0], egui::Button::new(lbl))
                                        .clicked()
                                    {
                                        editor.show_password = !editor.show_password;
                                    }
                                });
                                ui.add_space(6.0);
                                ui.checkbox(
                                    &mut editor.save_password_checked,
                                    "Save password in Windows Credential Manager",
                                );
                                if !editor.password_input.is_empty() {
                                    editor.save_password_checked = true;
                                    editor.clear_saved_password = false;
                                }
                            }
                        }

                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Security").size(12.0).color(TEXT_SECONDARY));
                            ui.add_space(8.0);
                            egui::ComboBox::from_id_salt("editor_security")
                                .width(200.0)
                                .selected_text(match editor.profile.security {
                                    SecurityMode::Auto => "Automatic (NLA + TLS)",
                                    SecurityMode::Nla => "Network Level Auth (NLA)",
                                    SecurityMode::Tls => "TLS only",
                                })
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut editor.profile.security,
                                        SecurityMode::Auto,
                                        "Automatic (NLA + TLS)",
                                    );
                                    ui.selectable_value(
                                        &mut editor.profile.security,
                                        SecurityMode::Nla,
                                        "Network Level Auth (NLA)",
                                    );
                                    ui.selectable_value(
                                        &mut editor.profile.security,
                                        SecurityMode::Tls,
                                        "TLS only",
                                    );
                                });
                            ui.add_space(16.0);
                            ui.checkbox(&mut editor.profile.favorite, "Pin to Favorites");
                        });

                        if let Some(fp) = editor.profile.trusted_cert_fingerprint.clone() {
                            ui.add_space(12.0);
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Trusted certificate:")
                                        .size(12.0)
                                        .color(TEXT_SECONDARY),
                                );
                                let short = if fp.len() > 23 {
                                    format!("{}…", &fp[..23])
                                } else {
                                    fp
                                };
                                ui.label(
                                    RichText::new(short)
                                        .font(FontId::new(11.5, FontFamily::Monospace))
                                        .color(TEXT_MUTED),
                                );
                                if ui.small_button("Forget").clicked() {
                                    editor.profile.trusted_cert_fingerprint = None;
                                }
                            });
                        }
                    });
                }
                EditorTab::Display => {
                    draw_fluent_card(ui, "Monitors", |ui| {
                        let selected_list = resolve_selected_monitors(
                            &monitors,
                            &editor.profile.monitor_mode,
                            editor.profile.selected_monitor_index,
                        );
                        draw_monitor_topology_preview(ui, &monitors, &selected_list);
                        ui.add_space(12.0);

                        ui.horizontal(|ui| {
                            let is_single =
                                matches!(editor.profile.monitor_mode, MonitorMode::Single);
                            let is_all =
                                matches!(editor.profile.monitor_mode, MonitorMode::AllMonitors);
                            let is_sel =
                                matches!(editor.profile.monitor_mode, MonitorMode::Selected(_));

                            if ui.selectable_label(is_single, "Single monitor").clicked() {
                                editor.profile.monitor_mode = MonitorMode::Single;
                            }
                            if ui.selectable_label(is_all, "Use all monitors").clicked() {
                                editor.profile.monitor_mode = MonitorMode::AllMonitors;
                                editor.profile.start_fullscreen = true;
                                editor.profile.fit_monitor = true;
                            }
                            if monitors.len() > 1
                                && ui
                                    .selectable_label(is_sel, "Select specific monitors")
                                    .clicked()
                            {
                                let all_idx: Vec<usize> = (0..monitors.len()).collect();
                                editor.profile.monitor_mode = MonitorMode::Selected(all_idx);
                                editor.profile.start_fullscreen = true;
                                editor.profile.fit_monitor = true;
                            }
                        });

                        ui.add_space(8.0);

                        match &mut editor.profile.monitor_mode {
                            MonitorMode::Single => {
                                let cur = monitors
                                    .get(editor.profile.selected_monitor_index)
                                    .or_else(|| monitors.first());
                                let cur_label = cur
                                    .map(|m| m.display_label())
                                    .unwrap_or_else(|| "Primary".to_owned());
                                egui::ComboBox::from_id_salt("single_monitor_pick")
                                    .width(280.0)
                                    .selected_text(cur_label)
                                    .show_ui(ui, |ui| {
                                        for m in &monitors {
                                            ui.selectable_value(
                                                &mut editor.profile.selected_monitor_index,
                                                m.index,
                                                m.display_label(),
                                            );
                                        }
                                    });
                            }
                            MonitorMode::AllMonitors => {
                                if let Some(b) = combined_bounds(&monitors) {
                                    ui.label(
                                        RichText::new(format!(
                                            "Spans all {} monitor(s) ({}×{} combined borderless full screen)",
                                            monitors.len(),
                                            b.width,
                                            b.height
                                        ))
                                        .size(12.5)
                                        .color(TEXT_SECONDARY),
                                    );
                                }
                            }
                            MonitorMode::Selected(indices) => {
                                for m in &monitors {
                                    let mut checked = indices.contains(&m.index);
                                    if ui.checkbox(&mut checked, m.display_label()).changed() {
                                        if checked && !indices.contains(&m.index) {
                                            indices.push(m.index);
                                        } else if !checked && indices.len() > 1 {
                                            indices.retain(|&i| i != m.index);
                                        }
                                    }
                                }
                            }
                        }
                    });

                    ui.add_space(12.0);

                    draw_fluent_card(ui, "Resolution and colors", |ui| {
                        ui.checkbox(
                            &mut editor.profile.start_fullscreen,
                            "Start in borderless full screen (fits selected monitor(s))",
                        );
                        ui.checkbox(
                            &mut editor.profile.resources.dynamic_resize,
                            "Dynamically resize remote desktop when switching modes",
                        );

                        if !editor.profile.start_fullscreen
                            && matches!(editor.profile.monitor_mode, MonitorMode::Single)
                        {
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                ui.checkbox(&mut editor.profile.fit_monitor, "Fit monitor");
                                if !editor.profile.fit_monitor {
                                    ui.add_space(12.0);
                                    ui.add_sized(
                                        [76.0, 28.0],
                                        egui::TextEdit::singleline(&mut editor.width_text)
                                            .font(FontId::new(13.0, FontFamily::Monospace)),
                                    );
                                    ui.label("×");
                                    ui.add_sized(
                                        [76.0, 28.0],
                                        egui::TextEdit::singleline(&mut editor.height_text)
                                            .font(FontId::new(13.0, FontFamily::Monospace)),
                                    );
                                }
                            });
                        }

                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Color depth").size(12.0).color(TEXT_SECONDARY));
                            ui.add_space(8.0);
                            egui::ComboBox::from_id_salt("editor_color_depth")
                                .width(220.0)
                                .selected_text(editor.profile.color_depth.label())
                                .show_ui(ui, |ui| {
                                    for d in [
                                        ColorDepth::TrueColor32,
                                        ColorDepth::TrueColor24,
                                        ColorDepth::HighColor16,
                                    ] {
                                        ui.selectable_value(
                                            &mut editor.profile.color_depth,
                                            d,
                                            d.label(),
                                        );
                                    }
                                });
                        });
                    });
                }
                EditorTab::LocalResources => {
                    draw_fluent_card(ui, "Clipboard, drives, and audio", |ui| {
                        ui.checkbox(
                            &mut editor.profile.resources.clipboard,
                            "Clipboard redirection (copy and paste between PCs)",
                        );
                        ui.add_space(10.0);
                        ui.checkbox(
                            &mut editor.profile.resources.redirect_drive,
                            "Redirect a local folder as a remote drive",
                        );
                        if editor.profile.resources.redirect_drive {
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    ui.label(
                                        RichText::new("Share name")
                                            .size(12.0)
                                            .color(TEXT_SECONDARY),
                                    );
                                    ui.add_space(4.0);
                                    ui.add_sized(
                                        [140.0, 32.0],
                                        egui::TextEdit::singleline(
                                            &mut editor.profile.resources.drive_name,
                                        )
                                        .hint_text("LocalShare"),
                                    );
                                });
                                ui.add_space(12.0);
                                ui.vertical(|ui| {
                                    ui.label(
                                        RichText::new("Local folder path")
                                            .size(12.0)
                                            .color(TEXT_SECONDARY),
                                    );
                                    ui.add_space(4.0);
                                    ui.add_sized(
                                        [328.0, 32.0],
                                        egui::TextEdit::singleline(
                                            &mut editor.profile.resources.drive_path,
                                        )
                                        .hint_text("C:\\Users\\Public\\Documents"),
                                    );
                                });
                            });
                        }

                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Remote audio")
                                    .size(12.0)
                                    .color(TEXT_SECONDARY),
                            );
                            ui.add_space(8.0);
                            egui::ComboBox::from_id_salt("editor_audio_mode")
                                .width(220.0)
                                .selected_text(editor.profile.resources.audio_mode.label())
                                .show_ui(ui, |ui| {
                                    for mode in [
                                        AudioMode::PlayLocal,
                                        AudioMode::PlayRemote,
                                        AudioMode::DoNotPlay,
                                    ] {
                                        ui.selectable_value(
                                            &mut editor.profile.resources.audio_mode,
                                            mode,
                                            mode.label(),
                                        );
                                    }
                                });
                        });
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Windows key combinations")
                                    .size(12.0)
                                    .color(TEXT_SECONDARY),
                            );
                            ui.add_space(8.0);
                            egui::ComboBox::from_id_salt("editor_keyboard_mode")
                                .width(220.0)
                                .selected_text(editor.profile.resources.keyboard_mode.label())
                                .show_ui(ui, |ui| {
                                    for mode in [
                                        KeyboardHookMode::OnRemote,
                                        KeyboardHookMode::OnlyFullScreen,
                                        KeyboardHookMode::OnLocal,
                                    ] {
                                        ui.selectable_value(
                                            &mut editor.profile.resources.keyboard_mode,
                                            mode,
                                            mode.label(),
                                        );
                                    }
                                });
                        });
                    });
                }
                EditorTab::Experience => {
                    draw_fluent_card(ui, "Connection speed and visual effects", |ui| {
                        let mut selected_bw = editor.profile.bandwidth;
                        egui::ComboBox::from_id_salt("editor_bandwidth")
                            .width(340.0)
                            .selected_text(selected_bw.label())
                            .show_ui(ui, |ui| {
                                for preset in [
                                    BandwidthPreset::Auto,
                                    BandwidthPreset::Lan,
                                    BandwidthPreset::BroadbandHigh,
                                    BandwidthPreset::BroadbandLow,
                                    BandwidthPreset::Modem,
                                    BandwidthPreset::Custom,
                                ] {
                                    ui.selectable_value(&mut selected_bw, preset, preset.label());
                                }
                            });
                        if selected_bw != editor.profile.bandwidth {
                            editor.profile.bandwidth = selected_bw;
                            if selected_bw != BandwidthPreset::Custom {
                                editor.profile.experience = selected_bw.experience_defaults();
                                editor.profile.color_depth =
                                    selected_bw.recommended_color_depth();
                            }
                        }

                        ui.add_space(12.0);
                        let mut changed = false;
                        changed |= ui
                            .checkbox(
                                &mut editor.profile.experience.desktop_background,
                                "Desktop background",
                            )
                            .changed();
                        changed |= ui
                            .checkbox(
                                &mut editor.profile.experience.font_smoothing,
                                "Font smoothing",
                            )
                            .changed();
                        changed |= ui
                            .checkbox(
                                &mut editor.profile.experience.desktop_composition,
                                "Desktop composition",
                            )
                            .changed();
                        changed |= ui
                            .checkbox(
                                &mut editor.profile.experience.full_window_drag,
                                "Show window contents while dragging",
                            )
                            .changed();
                        changed |= ui
                            .checkbox(
                                &mut editor.profile.experience.menu_animations,
                                "Menu and window animation",
                            )
                            .changed();
                        changed |= ui
                            .checkbox(
                                &mut editor.profile.experience.visual_styles,
                                "Visual styles",
                            )
                            .changed();

                        ui.add_space(12.0);
                        ui.label(
                            RichText::new("Streaming compression")
                                .size(12.0)
                                .color(TEXT_SECONDARY),
                        );
                        ui.add_space(4.0);
                        changed |= ui
                            .checkbox(
                                &mut editor.profile.experience.adaptive_gfx,
                                "Adaptive Graphics Pipeline (H.264 / RDPGFX — dynamic bitrate & high FPS)",
                            )
                            .changed();
                        changed |= ui
                            .checkbox(
                                &mut editor.profile.experience.remotefx,
                                "RemoteFX / QOI tile compression (recommended for smoother motion)",
                            )
                            .changed();
                        changed |= ui
                            .checkbox(
                                &mut editor.profile.experience.lossy_compression,
                                "Allow color subsampling for lower bandwidth",
                            )
                            .changed();
                        if editor.profile.color_depth == ColorDepth::HighColor16
                            && editor.profile.experience.remotefx
                        {
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(
                                    "RemoteFX automatically negotiates 32-bit color and Desktop Composition when connected.",
                                )
                                .size(11.5)
                                .color(TEXT_MUTED),
                            );
                        }
                        if changed {
                            editor.profile.bandwidth = BandwidthPreset::Custom;
                        }
                    });
                }
            }

            ui.add_space(20.0);

            ui.horizontal(|ui| {
                let save_btn =
                    egui::Button::new(RichText::new("Save").size(13.5).color(ACCENT_TEXT))
                        .fill(ACCENT)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(4))
                        .min_size(egui::vec2(104.0, 34.0));
                if ui.add(save_btn).clicked() {
                    if let Some(p) = editor.validate_and_finalize() {
                        save_only = Some(p);
                    }
                }

                let connect_btn = egui::Button::new(RichText::new("Save & Connect").size(13.5))
                    .corner_radius(CornerRadius::same(4))
                    .min_size(egui::vec2(132.0, 34.0));
                if ui.add(connect_btn).clicked() {
                    if let Some(p) = editor.validate_and_finalize() {
                        save_and_connect = Some(p);
                    }
                }

                if ui
                    .add_sized([88.0, 34.0], egui::Button::new("Cancel"))
                    .clicked()
                {
                    close_editor = true;
                }
            });
        });

        if let Some(mut p) = save_only.or_else(|| save_and_connect.clone()) {
            let mut cred_op_error: Option<String> = None;
            let mut transient_secret: Option<String> = None;

            if let Some(ref editor_state) = self.editor {
                if p.credential_id.is_some() {
                    let _ = credentials::delete_profile_secret(&p.id);
                    p.has_stored_secret = false;
                } else if editor_state.clear_saved_password {
                    if let Err(err) = credentials::delete_profile_secret(&p.id) {
                        cred_op_error = Some(err);
                    } else {
                        p.has_stored_secret = false;
                    }
                } else if !editor_state.password_input.is_empty() {
                    if editor_state.save_password_checked {
                        if let Err(err) = credentials::save_profile_secret(
                            &p.id,
                            &p.username,
                            &editor_state.password_input,
                        ) {
                            cred_op_error = Some(err);
                        } else {
                            p.has_stored_secret = true;
                        }
                    } else {
                        transient_secret = Some(editor_state.password_input.clone());
                    }
                }
            }

            if let Some(err) = cred_op_error {
                if let Some(editor_state) = self.editor.as_mut() {
                    editor_state.validation_error = Some(err);
                }
                return;
            }

            if let Some(existing) = self.store.profiles.iter_mut().find(|e| e.id == p.id) {
                *existing = p.clone();
            } else {
                self.store.profiles.push(p.clone());
            }
            storage::save_profiles(&self.store);
            self.editor = None;

            if save_and_connect.is_some() {
                if let Some(secret) = transient_secret {
                    self.launch_session_window(ctx, p, secret);
                } else {
                    self.initiate_connect(ctx, p, false);
                }
            } else if let Some(mut s) = transient_secret {
                credentials::zeroize_string(&mut s);
            }
        } else if close_editor {
            self.editor = None;
        }
    }

    fn render_passwords_page(&mut self, ui: &mut egui::Ui) {
        ui.set_max_width(680.0);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Password store")
                    .size(28.0)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let add_btn = egui::Button::new(
                    RichText::new("Add credential")
                        .size(13.0)
                        .color(ACCENT_TEXT),
                )
                .fill(ACCENT)
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(4))
                .min_size(egui::vec2(124.0, 32.0));
                if ui.add(add_btn).clicked() {
                    self.credential_editor = Some(CredentialEditorState {
                        editing_id: None,
                        label: String::new(),
                        username: String::new(),
                        domain: String::new(),
                        password: String::new(),
                        show_password: false,
                        validation_error: None,
                    });
                }
            });
        });
        ui.add_space(4.0);
        ui.label(
            RichText::new(
                "Passwords are encrypted by Windows Credential Manager and never written to profiles.json.",
            )
            .size(12.5)
            .color(TEXT_SECONDARY),
        );
        ui.add_space(16.0);

        if !credentials::is_supported() {
            egui::Frame::new()
                .fill(ERR_BG)
                .stroke(Stroke::new(1.0, ERR_BORDER))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(
                            "Windows Credential Manager is unavailable on this platform. Password storage is disabled.",
                        )
                        .size(12.5)
                        .color(ERR_TEXT),
                    );
                });
            ui.add_space(12.0);
        }

        let mut edit_target: Option<SavedCredentialMeta> = None;
        let mut delete_cred_id: Option<String> = None;
        let mut forget_pc_id: Option<String> = None;

        draw_fluent_card(ui, "Saved credentials", |ui| {
            if self.store.credentials.is_empty() {
                ui.label(
                    RichText::new(
                        "No reusable credentials saved yet. Add one here to sign in across multiple PCs without retyping passwords.",
                    )
                    .size(12.5)
                    .color(TEXT_SECONDARY),
                );
            } else {
                for (idx, cred) in self.store.credentials.iter().enumerate() {
                    if idx > 0 {
                        ui.add_space(8.0);
                    }
                    let used_count = self
                        .store
                        .profiles
                        .iter()
                        .filter(|p| p.credential_id.as_deref() == Some(cred.id.as_str()))
                        .count();
                    egui::Frame::new()
                        .fill(CONTROL_BG)
                        .stroke(Stroke::new(1.0, STROKE_SUBTLE))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(12, 10))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    ui.label(
                                        RichText::new(&cred.label)
                                            .size(13.5)
                                            .color(TEXT_PRIMARY),
                                    );
                                    ui.add_space(2.0);
                                    let vault_ok = credentials::has_vault_secret(&cred.id);
                                    let acct_line = if vault_ok {
                                        format!(
                                            "{}  •  Stored in vault  •  Used by {} PC(s)",
                                            cred.display_account(),
                                            used_count
                                        )
                                    } else {
                                        format!(
                                            "{}  •  Secret missing in vault  •  Used by {} PC(s)",
                                            cred.display_account(),
                                            used_count
                                        )
                                    };
                                    ui.label(
                                        RichText::new(acct_line)
                                            .font(FontId::new(12.0, FontFamily::Monospace))
                                            .color(if vault_ok {
                                                TEXT_SECONDARY
                                            } else {
                                                ERR_TEXT
                                            }),
                                    );
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui
                                            .button(RichText::new("Delete").color(ERR_TEXT))
                                            .clicked()
                                        {
                                            delete_cred_id = Some(cred.id.clone());
                                        }
                                        if ui.button("Edit").clicked() {
                                            edit_target = Some(cred.clone());
                                        }
                                    },
                                );
                            });
                        });
                }
            }
        });

        ui.add_space(12.0);

        let per_pc: Vec<PcProfile> = self
            .store
            .profiles
            .iter()
            .filter(|p| p.has_stored_secret && p.credential_id.is_none())
            .cloned()
            .collect();
        draw_fluent_card(ui, "Per-PC saved passwords", |ui| {
            if per_pc.is_empty() {
                ui.label(
                    RichText::new(
                        "No PC-specific passwords stored. Choose \"Remember password\" when connecting to save one.",
                    )
                    .size(12.5)
                    .color(TEXT_SECONDARY),
                );
            } else {
                for (idx, pc) in per_pc.iter().enumerate() {
                    if idx > 0 {
                        ui.add_space(8.0);
                    }
                    egui::Frame::new()
                        .fill(CONTROL_BG)
                        .stroke(Stroke::new(1.0, STROKE_SUBTLE))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(12, 10))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    ui.label(
                                        RichText::new(pc.display_title())
                                            .size(13.5)
                                            .color(TEXT_PRIMARY),
                                    );
                                    ui.add_space(2.0);
                                    let acct = if pc.domain.trim().is_empty() {
                                        pc.username.clone()
                                    } else {
                                        format!("{}\\{}", pc.domain.trim(), pc.username)
                                    };
                                    let vault_ok = credentials::has_profile_secret(&pc.id);
                                    let detail = if vault_ok {
                                        format!("{}:{}  •  {}  •  Stored in vault", pc.host, pc.port, acct)
                                    } else {
                                        format!(
                                            "{}:{}  •  {}  •  Secret missing in vault",
                                            pc.host, pc.port, acct
                                        )
                                    };
                                    ui.label(
                                        RichText::new(detail)
                                            .font(FontId::new(12.0, FontFamily::Monospace))
                                            .color(if vault_ok {
                                                TEXT_SECONDARY
                                            } else {
                                                ERR_TEXT
                                            }),
                                    );
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui
                                            .button(RichText::new("Forget").color(ERR_TEXT))
                                            .clicked()
                                        {
                                            forget_pc_id = Some(pc.id.clone());
                                        }
                                    },
                                );
                            });
                        });
                }
            }
        });

        if let Some(cred) = edit_target {
            self.credential_editor = Some(CredentialEditorState {
                editing_id: Some(cred.id),
                label: cred.label,
                username: cred.username,
                domain: cred.domain,
                password: String::new(),
                show_password: false,
                validation_error: None,
            });
        }
        if let Some(id) = delete_cred_id {
            if let Err(err) = credentials::delete_vault_secret(&id) {
                self.banner_error = Some(err);
            } else {
                self.store.credentials.retain(|c| c.id != id);
                for p in &mut self.store.profiles {
                    if p.credential_id.as_deref() == Some(id.as_str()) {
                        p.credential_id = None;
                    }
                }
                storage::save_profiles(&self.store);
            }
        }
        if let Some(pc_id) = forget_pc_id {
            if let Err(err) = credentials::delete_profile_secret(&pc_id) {
                self.banner_error = Some(err);
            } else if let Some(p) = self.store.profiles.iter_mut().find(|p| p.id == pc_id) {
                p.has_stored_secret = false;
                storage::save_profiles(&self.store);
            }
        }
    }

    fn render_credential_editor_modal(&mut self, ctx: &egui::Context) {
        let mut save_entry: Option<(Option<String>, String, String, String, String)> = None;
        let mut cancel = false;

        if let Some(ce) = self.credential_editor.as_mut() {
            let is_new = ce.editing_id.is_none();
            egui::Window::new(if is_new {
                "Add credential"
            } else {
                "Edit credential"
            })
            .collapsible(false)
            .resizable(false)
            .auto_sized()
            .anchor(Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.set_width(380.0);

                ui.label(RichText::new("Label").size(12.0).color(TEXT_SECONDARY));
                ui.add_space(4.0);
                ui.add_sized(
                    [380.0, 30.0],
                    egui::TextEdit::singleline(&mut ce.label).hint_text("e.g. Work Admin"),
                );

                ui.add_space(10.0);
                ui.label(RichText::new("Username").size(12.0).color(TEXT_SECONDARY));
                ui.add_space(4.0);
                ui.add_sized(
                    [380.0, 30.0],
                    egui::TextEdit::singleline(&mut ce.username).hint_text("Administrator"),
                );

                ui.add_space(10.0);
                ui.label(
                    RichText::new("Domain (optional)")
                        .size(12.0)
                        .color(TEXT_SECONDARY),
                );
                ui.add_space(4.0);
                ui.add_sized(
                    [380.0, 30.0],
                    egui::TextEdit::singleline(&mut ce.domain).hint_text("CORP"),
                );

                ui.add_space(10.0);
                ui.label(RichText::new("Password").size(12.0).color(TEXT_SECONDARY));
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [308.0, 30.0],
                        egui::TextEdit::singleline(&mut ce.password)
                            .password(!ce.show_password)
                            .hint_text(if is_new {
                                "Enter password"
                            } else {
                                "Leave blank to keep existing password"
                            }),
                    );
                    let lbl = if ce.show_password { "Hide" } else { "Show" };
                    if ui.add_sized([64.0, 30.0], egui::Button::new(lbl)).clicked() {
                        ce.show_password = !ce.show_password;
                    }
                });

                if let Some(ref err) = ce.validation_error {
                    ui.add_space(8.0);
                    ui.add(
                        egui::Label::new(RichText::new(err).size(12.0).color(ERR_TEXT)).wrap(),
                    );
                }

                ui.add_space(16.0);
                ui.horizontal(|ui| {
                    let save_btn =
                        egui::Button::new(RichText::new("Save").size(13.5).color(ACCENT_TEXT))
                            .fill(ACCENT)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(4))
                            .min_size(egui::vec2(104.0, 34.0));
                    if ui.add(save_btn).clicked() {
                        let label = ce.label.trim().to_owned();
                        let username = ce.username.trim().to_owned();
                        let domain = ce.domain.trim().to_owned();
                        if label.is_empty() {
                            ce.validation_error = Some("Label must not be empty.".to_owned());
                        } else if username.is_empty() {
                            ce.validation_error = Some("Username must not be empty.".to_owned());
                        } else if is_new && ce.password.is_empty() {
                            ce.validation_error = Some("Password must not be empty.".to_owned());
                        } else {
                            ce.validation_error = None;
                            save_entry = Some((
                                ce.editing_id.clone(),
                                label,
                                username,
                                domain,
                                ce.password.clone(),
                            ));
                        }
                    }
                    if ui
                        .add_sized([84.0, 34.0], egui::Button::new("Cancel"))
                        .clicked()
                        || ui.input(|i| i.key_pressed(egui::Key::Escape))
                    {
                        cancel = true;
                    }
                });
            });
        }

        if let Some((editing_id, label, username, domain, mut password)) = save_entry {
            if let Some(existing_id) = editing_id {
                let write_res = if password.is_empty() {
                    Ok(())
                } else {
                    credentials::save_vault_secret(&existing_id, &username, &password)
                };
                credentials::zeroize_string(&mut password);
                match write_res {
                    Ok(()) => {
                        if let Some(meta) = self
                            .store
                            .credentials
                            .iter_mut()
                            .find(|c| c.id == existing_id)
                        {
                            meta.label = label;
                            meta.username = username;
                            meta.domain = domain;
                            meta.touch_updated_at();
                        }
                        storage::save_profiles(&self.store);
                        self.credential_editor = None;
                    }
                    Err(err) => {
                        if let Some(ce) = self.credential_editor.as_mut() {
                            ce.validation_error = Some(err);
                        }
                    }
                }
            } else {
                let meta = SavedCredentialMeta::new(label, username.clone(), domain);
                let write_res = credentials::save_vault_secret(&meta.id, &username, &password);
                credentials::zeroize_string(&mut password);
                match write_res {
                    Ok(()) => {
                        self.store.credentials.push(meta);
                        storage::save_profiles(&self.store);
                        self.credential_editor = None;
                    }
                    Err(err) => {
                        if let Some(ce) = self.credential_editor.as_mut() {
                            ce.validation_error = Some(err);
                        }
                    }
                }
            }
        } else if cancel {
            self.credential_editor = None;
        }
    }

    fn render_settings_page(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        ui.set_max_width(680.0);
        ui.label(
            RichText::new("Settings")
                .size(28.0)
                .strong()
                .color(TEXT_PRIMARY),
        );
        ui.add_space(16.0);

        draw_fluent_card(ui, "Updates", |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Installed version")
                        .size(12.5)
                        .color(TEXT_SECONDARY),
                );
                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!("v{}", updater::CURRENT_VERSION))
                        .font(FontId::new(12.5, FontFamily::Monospace))
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!(
                        "github.com/{}/{}",
                        updater::GITHUB_REPO_OWNER,
                        updater::GITHUB_REPO_NAME
                    ))
                    .font(FontId::new(11.5, FontFamily::Monospace))
                    .color(TEXT_MUTED),
                );
            });
            ui.add_space(8.0);

            let prev_auto = self.store.auto_check_updates;
            ui.checkbox(
                &mut self.store.auto_check_updates,
                "Automatically check GitHub Releases on launch",
            );
            if self.store.auto_check_updates != prev_auto {
                storage::save_profiles(&self.store);
            }
            ui.add_space(10.0);

            match self.update_state.clone() {
                AppUpdateState::Idle => {
                    if ui.button("Check for updates").clicked() {
                        self.start_update_check(ctx, false);
                    }
                }
                AppUpdateState::Checking { .. } => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new("Checking GitHub Releases...")
                                .size(12.5)
                                .color(TEXT_SECONDARY),
                        );
                    });
                }
                AppUpdateState::UpToDate { checked_version } => {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("Up to date (latest is {checked_version})"))
                                .size(12.5)
                                .color(LIVE_GREEN),
                        );
                        ui.add_space(10.0);
                        if ui.button("Check again").clicked() {
                            self.start_update_check(ctx, false);
                        }
                    });
                }
                AppUpdateState::Available(rel) => {
                    ui.horizontal(|ui| {
                        let mb = rel.asset_size as f64 / 1_048_576.0;
                        ui.label(
                            RichText::new(format!(
                                "Update ready: {} ({:.1} MB, SHA-256 verified)",
                                rel.tag_name, mb
                            ))
                            .size(13.0)
                            .color(TEXT_PRIMARY),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Check again").clicked() {
                                self.start_update_check(ctx, false);
                            }
                            let install_btn = egui::Button::new(
                                RichText::new(format!("Download & install {}", rel.tag_name))
                                    .size(12.5)
                                    .color(ACCENT_TEXT),
                            )
                            .fill(ACCENT)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(4));
                            if ui.add(install_btn).clicked() {
                                self.start_update_install(ctx, rel.clone());
                            }
                        });
                    });
                    ui.add_space(4.0);
                    ui.hyperlink_to(
                        RichText::new("View release on GitHub")
                            .size(12.0)
                            .color(ACCENT),
                        &rel.html_url,
                    );
                    if !rel.release_notes.trim().is_empty() {
                        ui.add_space(8.0);
                        egui::Frame::new()
                            .fill(CONTROL_BG)
                            .stroke(Stroke::new(1.0, STROKE_SUBTLE))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(Margin::same(10))
                            .show(ui, |ui| {
                                egui::ScrollArea::vertical()
                                    .max_height(120.0)
                                    .id_salt("update_notes_scroll")
                                    .show(ui, |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(rel.release_notes.trim())
                                                    .size(12.0)
                                                    .color(TEXT_SECONDARY),
                                            )
                                            .wrap(),
                                        );
                                    });
                            });
                    }
                }
                AppUpdateState::Installing {
                    release,
                    downloaded,
                    total,
                    stage,
                } => {
                    ui.label(
                        RichText::new(format!("Installing {} — {}", release.tag_name, stage))
                            .size(12.5)
                            .color(TEXT_PRIMARY),
                    );
                    if let Some(tot) = total {
                        if tot > 0 {
                            ui.add_space(6.0);
                            let frac = (downloaded as f32 / tot as f32).clamp(0.0, 1.0);
                            ui.add(egui::ProgressBar::new(frac).desired_height(6.0));
                        }
                    }
                }
                AppUpdateState::Error(err) => {
                    ui.add(
                        egui::Label::new(RichText::new(&err).size(12.5).color(ERR_TEXT)).wrap(),
                    );
                    ui.add_space(8.0);
                    if ui.button("Retry check").clicked() {
                        self.start_update_check(ctx, false);
                    }
                }
            }
        });

        ui.add_space(12.0);

        draw_fluent_card(ui, "Graphics renderer", |ui| {
            // Active backend readout
            ui.horizontal(|ui| {
                let (dot_r, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), Sense::hover());
                ui.painter().circle_filled(dot_r.center(), 4.0, LIVE_GREEN);
                ui.label(
                    RichText::new("Active")
                        .size(12.0)
                        .color(TEXT_MUTED),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(&self.graphics_info.active_backend_label)
                        .font(FontId::new(12.5, FontFamily::Monospace))
                        .color(TEXT_PRIMARY),
                );
            });
            ui.add_space(12.0);

            // Renderer mode selector combobox
            let prev_renderer = self.store.renderer_preference;
            ui.horizontal(|ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(148.0, 28.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.label(
                            RichText::new("Rendering backend")
                                .size(13.0)
                                .color(TEXT_PRIMARY),
                        );
                    },
                );
                egui::ComboBox::from_id_salt("settings_renderer_mode")
                    .width(292.0)
                    .selected_text(self.store.renderer_preference.label())
                    .show_ui(ui, |ui| {
                        for &mode in RendererPreference::ALL {
                            ui.selectable_value(
                                &mut self.store.renderer_preference,
                                mode,
                                mode.label(),
                            );
                        }
                    });
            });
            if self.store.renderer_preference != prev_renderer {
                storage::save_profiles(&self.store);
            }
            ui.add_space(4.0);
            ui.label(
                RichText::new(self.store.renderer_preference.description())
                    .size(12.0)
                    .color(TEXT_SECONDARY),
            );
            ui.add_space(12.0);

            // Presentation / VSync mode selector combobox (GPU backends)
            let prev_present = self.store.present_mode;
            let gpu_present_enabled = self.store.renderer_preference.uses_gpu_present_mode();
            ui.add_enabled_ui(gpu_present_enabled, |ui| {
                ui.horizontal(|ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(148.0, 28.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.label(
                                RichText::new("Present / VSync")
                                    .size(13.0)
                                    .color(if gpu_present_enabled {
                                        TEXT_PRIMARY
                                    } else {
                                        TEXT_MUTED
                                    }),
                            );
                        },
                    );
                    egui::ComboBox::from_id_salt("settings_present_mode")
                        .width(292.0)
                        .selected_text(self.store.present_mode.label())
                        .show_ui(ui, |ui| {
                            for &pm in PresentModePreference::ALL {
                                ui.selectable_value(&mut self.store.present_mode, pm, pm.label());
                            }
                        });
                });
            });
            if self.store.present_mode != prev_present {
                storage::save_profiles(&self.store);
            }
            if !gpu_present_enabled {
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Present / VSync applies to GPU backends (DX12, Vulkan, OpenGL).")
                        .size(11.5)
                        .color(TEXT_MUTED),
                );
            } else if self.store.present_mode == PresentModePreference::Mailbox
                && matches!(
                    self.store.renderer_preference,
                    RendererPreference::Auto
                        | RendererPreference::Dx12
                        | RendererPreference::Dx12Warp
                        | RendererPreference::OpenGlWgpu
                )
            {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "DirectX 12 and OpenGL ES do not support Mailbox; Auto · No VSync will be used automatically (switch backend to Vulkan for Mailbox).",
                    )
                    .size(11.5)
                    .color(TEXT_MUTED),
                );
            }

            // Show immediate Apply & restart action whenever saved choice differs from running backend
            let pending_restart = self.store.renderer_preference
                != self.graphics_info.active_renderer_pref
                || (self.store.renderer_preference.uses_gpu_present_mode()
                    && self.store.present_mode != self.graphics_info.active_present_mode);
            if pending_restart {
                ui.add_space(12.0);
                egui::Frame::new()
                    .fill(CONTROL_BG)
                    .stroke(Stroke::new(1.0, STROKE_CONTROL))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Restart required to apply the new renderer settings")
                                    .size(12.5)
                                    .color(TEXT_PRIMARY),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let restart_btn = egui::Button::new(
                                        RichText::new("Apply & restart")
                                            .size(12.5)
                                            .color(ACCENT_TEXT),
                                    )
                                    .fill(ACCENT)
                                    .stroke(Stroke::NONE)
                                    .corner_radius(CornerRadius::same(4))
                                    .min_size(egui::vec2(124.0, 28.0));
                                    if ui.add(restart_btn).clicked() {
                                        storage::save_profiles(&self.store);
                                        match restart_current_process() {
                                            Ok(()) => {
                                                for s in &self.sessions {
                                                    if let Ok(g) = s.lock() {
                                                        g.request_disconnect();
                                                    }
                                                }
                                                ctx.send_viewport_cmd(
                                                    egui::ViewportCommand::Close,
                                                );
                                            }
                                            Err(err) => {
                                                self.banner_error = Some(format!(
                                                    "Settings saved, but automatic restart failed: {err}"
                                                ));
                                            }
                                        }
                                    }
                                },
                            );
                        });
                    });
            }

            // Detected adapters summary so the user knows which GPU backends exist on this machine
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Detected GPU adapters")
                        .size(12.0)
                        .color(TEXT_MUTED),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Rescan").size(11.5))
                                .corner_radius(CornerRadius::same(4)),
                        )
                        .clicked()
                    {
                        self.graphics_info.detected_adapters = list_detected_adapters();
                    }
                });
            });
            ui.add_space(4.0);
            if self.graphics_info.detected_adapters.is_empty() {
                ui.label(
                    RichText::new("No hardware GPU adapters reported (CPU Direct GDI recommended)")
                        .font(FontId::new(11.5, FontFamily::Monospace))
                        .color(TEXT_SECONDARY),
                );
            } else {
                for adapter in &self.graphics_info.detected_adapters {
                    ui.label(
                        RichText::new(adapter)
                            .font(FontId::new(11.5, FontFamily::Monospace))
                            .color(TEXT_SECONDARY),
                    );
                }
            }
        });

        ui.add_space(12.0);

        draw_fluent_card(ui, "Detected monitors", |ui| {
            draw_monitor_topology_preview(ui, &self.monitors, &self.monitors);
            ui.add_space(12.0);
            for m in &self.monitors {
                ui.label(
                    RichText::new(format!(
                        "{}  (origin {}, {})",
                        m.display_label(),
                        m.left,
                        m.top
                    ))
                    .font(FontId::new(12.5, FontFamily::Monospace))
                    .color(TEXT_SECONDARY),
                );
            }
            ui.add_space(10.0);
            if ui.button("Refresh displays").clicked() {
                self.monitors = enumerate_monitors();
            }
        });

        ui.add_space(12.0);

        draw_fluent_card(ui, "Keyboard shortcuts", |ui| {
            draw_shortcut_row(
                ui,
                "Ctrl+Alt+End",
                "Send Ctrl+Alt+Del (Secure Attention Sequence) to remote PC",
            );
            draw_shortcut_row(
                ui,
                "Ctrl+Alt+Pause",
                "Toggle borderless full screen in RDP window",
            );
            draw_shortcut_row(
                ui,
                "Ctrl+Alt+F",
                "Toggle borderless full screen in RDP window",
            );
            draw_shortcut_row(
                ui,
                "Alt+Tab / Win",
                "Forwarded directly to remote PC (configurable per PC in Local resources)",
            );
            draw_shortcut_row(
                ui,
                "Alt+PageUp / PageDown",
                "Switch remote windows (Alt+Tab / Alt+Shift+Tab; works even if antivirus blocks hooks)",
            );
            draw_shortcut_row(ui, "Enter", "Connect from password prompt");
        });
    }

    fn render_connect_password_modal(&mut self, ctx: &egui::Context) {
        let mut do_connect: Option<(PcProfile, String, bool)> = None;
        let mut cancel = false;

        if let Some(prompt) = self.connect_prompt.as_mut() {
            egui::Window::new(format!("Connect to {}", prompt.profile.display_title()))
                .collapsible(false)
                .resizable(false)
                .auto_sized()
                .anchor(Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .show(ctx, |ui| {
                    ui.set_width(368.0);
                    let monitor_desc = match &prompt.profile.monitor_mode {
                        MonitorMode::Single => "Single monitor".to_owned(),
                        MonitorMode::AllMonitors => "All monitors".to_owned(),
                        MonitorMode::Selected(v) => format!("{} monitors", v.len()),
                    };
                    ui.label(
                        RichText::new(format!(
                            "{}:{}  •  {}",
                            prompt.profile.host, prompt.profile.port, monitor_desc
                        ))
                        .font(FontId::new(12.0, FontFamily::Monospace))
                        .color(TEXT_MUTED),
                    );
                    ui.add_space(12.0);

                    ui.label(RichText::new("Username").size(12.0).color(TEXT_SECONDARY));
                    ui.add_space(4.0);
                    ui.add_sized(
                        [368.0, 30.0],
                        egui::TextEdit::singleline(&mut prompt.username)
                            .hint_text("Administrator"),
                    );

                    ui.add_space(10.0);
                    ui.label(RichText::new("Password").size(12.0).color(TEXT_SECONDARY));
                    ui.add_space(4.0);

                    let mut enter_pressed = false;
                    ui.horizontal(|ui| {
                        let resp = ui.add_sized(
                            [296.0, 30.0],
                            egui::TextEdit::singleline(&mut prompt.password)
                                .password(!prompt.show_password)
                                .hint_text("Enter password"),
                        );
                        if !prompt.focused_once {
                            resp.request_focus();
                            prompt.focused_once = true;
                        }
                        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            enter_pressed = true;
                        }

                        let lbl = if prompt.show_password { "Hide" } else { "Show" };
                        if ui.add_sized([64.0, 30.0], egui::Button::new(lbl)).clicked() {
                            prompt.show_password = !prompt.show_password;
                        }
                    });

                    if credentials::is_supported() && prompt.profile.credential_id.is_none() {
                        ui.add_space(8.0);
                        ui.checkbox(
                            &mut prompt.remember_password,
                            "Remember password securely (Windows Credential Manager)",
                        );
                    }

                    if let Some(ref val_err) = prompt.validation_error {
                        ui.add_space(8.0);
                        ui.add(
                            egui::Label::new(RichText::new(val_err).size(12.0).color(ERR_TEXT))
                                .wrap(),
                        );
                    }

                    ui.add_space(16.0);
                    ui.horizontal(|ui| {
                        let btn = egui::Button::new(
                            RichText::new("Connect").size(13.5).color(ACCENT_TEXT),
                        )
                        .fill(ACCENT)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(4))
                        .min_size(egui::vec2(112.0, 34.0));
                        if ui.add(btn).clicked() || enter_pressed {
                            let uname = prompt.username.trim().to_owned();
                            if uname.is_empty() {
                                prompt.validation_error =
                                    Some("Username must not be empty.".to_owned());
                            } else {
                                prompt.validation_error = None;
                                let mut p = prompt.profile.clone();
                                p.username = uname;
                                do_connect = Some((
                                    p,
                                    prompt.password.clone(),
                                    prompt.remember_password,
                                ));
                            }
                        }

                        if ui
                            .add_sized([84.0, 34.0], egui::Button::new("Cancel"))
                            .clicked()
                            || ui.input(|i| i.key_pressed(egui::Key::Escape))
                        {
                            cancel = true;
                        }
                    });
                });
        }

        if let Some((mut profile, password, remember)) = do_connect {
            if remember && !password.is_empty() && profile.credential_id.is_none() {
                match credentials::save_profile_secret(&profile.id, &profile.username, &password) {
                    Ok(()) => {
                        profile.has_stored_secret = true;
                        if let Some(stored) =
                            self.store.profiles.iter_mut().find(|p| p.id == profile.id)
                        {
                            stored.has_stored_secret = true;
                            stored.username = profile.username.clone();
                            storage::save_profiles(&self.store);
                        }
                    }
                    Err(err) => {
                        self.banner_error = Some(err);
                    }
                }
            }
            self.launch_session_window(ctx, profile, password);
        } else if cancel {
            self.connect_prompt = None;
        }
    }

    fn render_rdp_import_modal(&mut self, ctx: &egui::Context) {
        let mut import_path: Option<PathBuf> = None;
        let mut cancel = false;

        if let Some(path_text) = self.rdp_import_path.as_mut() {
            egui::Window::new("Import .rdp file")
                .collapsible(false)
                .resizable(false)
                .anchor(Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .fixed_size(egui::vec2(460.0, 160.0))
                .show(ctx, |ui| {
                    ui.label(
                        RichText::new(
                            "Paste the path to a Windows .rdp file, or drag and drop any .rdp file onto this window.",
                        )
                        .size(12.5)
                        .color(TEXT_SECONDARY),
                    );
                    ui.add_space(10.0);
                    let resp = ui.add_sized(
                        [ui.available_width(), 32.0],
                        egui::TextEdit::singleline(path_text)
                            .hint_text(r"C:\Users\you\Desktop\server.rdp")
                            .margin(egui::vec2(10.0, 6.0)),
                    );
                    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        let btn = egui::Button::new(
                            RichText::new("Import").size(13.0).color(ACCENT_TEXT),
                        )
                        .fill(ACCENT)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(4))
                        .min_size(egui::vec2(96.0, 32.0));
                        if ui.add(btn).clicked() || enter {
                            let cleaned = path_text.trim().trim_matches('"');
                            if !cleaned.is_empty() {
                                import_path = Some(PathBuf::from(cleaned));
                            }
                        }
                        if ui
                            .add_sized([84.0, 32.0], egui::Button::new("Cancel"))
                            .clicked()
                            || ui.input(|i| i.key_pressed(egui::Key::Escape))
                        {
                            cancel = true;
                        }
                    });
                });
        }

        if let Some(path) = import_path {
            self.rdp_import_path = None;
            self.import_rdp_from_path(&path);
        } else if cancel {
            self.rdp_import_path = None;
        }
    }

    /// Renders one complete frame of the Devices gallery and any active RDP sessions.
    /// Shared by both the GPU (`eframe` / `wgpu`) and CPU GDI (`egui_software_backend`) hosts.
    pub fn render_frame(&mut self, ctx: &egui::Context) {
        if !self.theme_applied {
            configure_windows11_theme(ctx);
            self.theme_applied = true;
        }

        if !self.startup_update_checked {
            self.startup_update_checked = true;
            if self.store.auto_check_updates {
                self.start_update_check(ctx, true);
            }
        }
        self.poll_updater(ctx);

        // Handle OS drag-and-drop of `.rdp` files onto the gallery window
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .filter(|p| {
                    p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("rdp"))
                })
                .collect()
        });
        for path in dropped {
            self.import_rdp_from_path(&path);
        }

        if let Some((profile, password)) = self.cli_auto_connect.take() {
            self.launch_session_window(ctx, profile, password);
        }

        self.last_direct_blit_target = None;

        // 1. Render the Main Windows 11 Devices Gallery window unless an embedded
        //    software-mode session currently owns the full viewport in borderless fullscreen
        let embedded_fullscreen = ctx.embed_viewports()
            && self
                .sessions
                .iter()
                .any(|s| s.lock().is_ok_and(|g| g.is_fullscreen()));
        if !embedded_fullscreen {
            self.render_gallery_shell(ctx);
            self.render_rdp_import_modal(ctx);
        }

        // 2. Poll and render each active RDP session:
        //    - On GPU (`eframe` / DX12): use `show_viewport_deferred` so incoming RDP frames render
        //      independently on the child window's swapchain without re-rendering the parent gallery.
        //    - On CPU direct GDI (`software_host`): render inline with zero-copy direct BitBlt.
        let mut still_open = Vec::with_capacity(self.sessions.len());
        let mut sessions = std::mem::take(&mut self.sessions);
        let embedded_mode = ctx.embed_viewports();
        let ppp = ctx.pixels_per_point().max(1.0);

        for session_arc in sessions.drain(..) {
            let outcome = if embedded_mode {
                let mut g = match session_arc.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                if !g.poll_events() {
                    SessionViewportOutcome::Close
                } else {
                    let out = g.render_viewport(ctx);
                    if let Some(blit) = g.direct_blit_target.take() {
                        // Prefer fullscreen blit target; otherwise keep the topmost active window's target
                        if blit.is_fullscreen || self.last_direct_blit_target.is_none() {
                            self.last_direct_blit_target = Some(blit);
                        }
                    }
                    out
                }
            } else {
                let (viewport_id, builder, prior_outcome) = {
                    let mut g = match session_arc.lock() {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                    let prior =
                        std::mem::replace(&mut g.pending_outcome, SessionViewportOutcome::KeepOpen);
                    (g.viewport_id, g.build_viewport_builder(ppp), prior)
                };

                if prior_outcome == SessionViewportOutcome::Close {
                    SessionViewportOutcome::Close
                } else {
                    let deferred_arc = Arc::clone(&session_arc);
                    let parent_ctx = ctx.clone();
                    ctx.show_viewport_deferred(viewport_id, builder, move |child_ctx, _class| {
                        let mut g = match deferred_arc.lock() {
                            Ok(g) => g,
                            Err(p) => p.into_inner(),
                        };
                        let res = g.render_deferred_contents(child_ctx);
                        if res != SessionViewportOutcome::KeepOpen {
                            if res == SessionViewportOutcome::Close {
                                g.request_disconnect();
                                // Hide immediately so no black frame lingers while ROOT prunes the viewport
                                child_ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                            }
                            g.pending_outcome = res;
                            // Explicitly wake ViewportId::ROOT because `request_repaint()` inside
                            // a deferred viewport callback only repaints the child viewport!
                            parent_ctx.request_repaint_of(egui::ViewportId::ROOT);
                        }
                    });
                    prior_outcome
                }
            };

            match outcome {
                SessionViewportOutcome::KeepOpen => {
                    still_open.push(session_arc);
                }
                SessionViewportOutcome::Close => {
                    // Omit `session_arc` from `still_open` and do NOT call
                    // `ctx.send_viewport_cmd_to(g.viewport_id, ...)` on ROOT, because
                    // any command targeting `g.viewport_id` re-adds it to ROOT's
                    // `viewport_output` and blocks `eframe::remove_viewports_not_in`.
                    if let Ok(g) = session_arc.lock() {
                        g.request_disconnect();
                    }
                }
                SessionViewportOutcome::TrustCertificate(fp) => {
                    let (profile_id, viewport_id) = session_arc
                        .lock()
                        .map(|g| (g.profile_id.clone(), g.viewport_id))
                        .unwrap_or_else(|_| (String::new(), egui::ViewportId::ROOT));
                    if let Some(p) = self.store.profiles.iter_mut().find(|p| p.id == profile_id) {
                        p.trusted_cert_fingerprint = Some(fp.clone());
                        storage::save_profiles(&self.store);
                    }
                    let seq = self.next_session_seq;
                    self.next_session_seq += 1;
                    if let Ok(mut g) = session_arc.lock() {
                        if let Err(e) = self.spawn_session_worker(ctx, &mut g, Some(fp), seq) {
                            g.status = SessionWindowStatus::Failed(ConnectionErrorInfo::simple(
                                ConnectionErrorCategory::Protocol,
                                "Session restart failed",
                                format!(
                                    "Failed to restart session after trusting certificate: {e}"
                                ),
                            ));
                        }
                    }
                    if !embedded_mode {
                        ctx.request_repaint_of(viewport_id);
                    }
                    still_open.push(session_arc);
                }
                SessionViewportOutcome::ReconnectNow => {
                    let (profile_id, viewport_id) = session_arc
                        .lock()
                        .map(|g| (g.profile_id.clone(), g.viewport_id))
                        .unwrap_or_else(|_| (String::new(), egui::ViewportId::ROOT));
                    let trusted_fp = self
                        .store
                        .profiles
                        .iter()
                        .find(|p| p.id == profile_id)
                        .and_then(|p| p.trusted_cert_fingerprint.clone());
                    let seq = self.next_session_seq;
                    self.next_session_seq += 1;
                    if let Ok(mut g) = session_arc.lock() {
                        if let Err(e) = self.spawn_session_worker(ctx, &mut g, trusted_fp, seq) {
                            g.status = SessionWindowStatus::Failed(ConnectionErrorInfo::simple(
                                ConnectionErrorCategory::Protocol,
                                "Reconnect failed",
                                format!("Reconnect failed: {e}"),
                            ));
                        }
                    }
                    if !embedded_mode {
                        ctx.request_repaint_of(viewport_id);
                    }
                    still_open.push(session_arc);
                }
                SessionViewportOutcome::RetryWithCredentials { username, password } => {
                    let (profile_id, viewport_id) = session_arc
                        .lock()
                        .map(|g| (g.profile_id.clone(), g.viewport_id))
                        .unwrap_or_else(|_| (String::new(), egui::ViewportId::ROOT));
                    let mut username_changed = false;
                    let mut update_saved_secret = false;
                    let trusted_fp = if let Some(p) =
                        self.store.profiles.iter_mut().find(|p| p.id == profile_id)
                    {
                        if p.username != username {
                            p.username = username.clone();
                            username_changed = true;
                        }
                        update_saved_secret = p.has_stored_secret && p.credential_id.is_none();
                        p.trusted_cert_fingerprint.clone()
                    } else {
                        None
                    };
                    if username_changed {
                        storage::save_profiles(&self.store);
                    }
                    if update_saved_secret && !password.is_empty() {
                        let _ = credentials::save_profile_secret(&profile_id, &username, &password);
                    }
                    let seq = self.next_session_seq;
                    self.next_session_seq += 1;
                    if let Ok(mut g) = session_arc.lock() {
                        g.session_config.username = username;
                        g.session_config.password = password;
                        g.reconnect_attempt = 0;
                        if let Err(e) = self.spawn_session_worker(ctx, &mut g, trusted_fp, seq) {
                            g.status = SessionWindowStatus::Failed(ConnectionErrorInfo::simple(
                                ConnectionErrorCategory::Protocol,
                                "Sign-in retry failed",
                                format!("Failed to restart session: {e}"),
                            ));
                        }
                    }
                    if !embedded_mode {
                        ctx.request_repaint_of(viewport_id);
                    }
                    still_open.push(session_arc);
                }
            }
        }
        self.sessions = still_open;

        if self.sessions.is_empty() {
            self.clipboard_host.detach_session();
        }
    }
}

impl eframe::App for RdpClientApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.render_frame(ctx);
    }
}

fn rail_nav_item(
    ui: &mut egui::Ui,
    label: &str,
    active: bool,
    paint_icon: impl FnOnce(&egui::Painter, Rect, bool),
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(56.0, 52.0), Sense::click());
    if active {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(4), CONTROL_BG);
        // Iconic Windows 11 NavigationView 3px × 18px centered accent pill
        let pill = Rect::from_min_size(
            Pos2::new(rect.left() + 1.0, rect.center().y - 9.0),
            egui::vec2(3.0, 18.0),
        );
        ui.painter()
            .rect_filled(pill, CornerRadius::same(2), ACCENT);
    } else if resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(4), CARD_BG);
    }

    let icon_rect = Rect::from_center_size(
        Pos2::new(rect.center().x, rect.top() + 19.0),
        egui::vec2(18.0, 18.0),
    );
    paint_icon(ui.painter(), icon_rect, active);

    ui.painter().text(
        Pos2::new(rect.center().x, rect.bottom() - 11.0),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(10.5),
        if active { TEXT_PRIMARY } else { TEXT_SECONDARY },
    );

    resp.clicked()
}

fn draw_monitor_topology_preview(
    ui: &mut egui::Ui,
    all: &[MonitorInfo],
    selected: &[MonitorInfo],
) {
    let (canvas, _) = ui.allocate_exact_size(egui::vec2(480.0, 96.0), Sense::hover());
    ui.painter()
        .rect_filled(canvas, CornerRadius::same(6), MICA_RAIL);
    ui.painter().rect_stroke(
        canvas,
        CornerRadius::same(6),
        Stroke::new(1.0, STROKE_SUBTLE),
        StrokeKind::Inside,
    );

    let Some(bounds) = combined_bounds(all) else {
        return;
    };
    let pad = 12.0;
    let avail_w = (canvas.width() - pad * 2.0).max(1.0);
    let avail_h = (canvas.height() - pad * 2.0).max(1.0);
    let scale = (avail_w / bounds.width as f32).min(avail_h / bounds.height as f32);

    let total_w = bounds.width as f32 * scale;
    let total_h = bounds.height as f32 * scale;
    let offset_x = canvas.center().x - total_w * 0.5;
    let offset_y = canvas.center().y - total_h * 0.5;

    for m in all {
        let is_selected = selected.iter().any(|s| s.index == m.index);
        let x = offset_x + (m.left - bounds.left) as f32 * scale;
        let y = offset_y + (m.top - bounds.top) as f32 * scale;
        let w = (m.width as f32 * scale - 2.0).max(18.0);
        let h = (m.height as f32 * scale - 2.0).max(14.0);
        let r = Rect::from_min_size(Pos2::new(x + 1.0, y + 1.0), egui::vec2(w, h));

        let fill = if is_selected {
            Color32::from_rgba_unmultiplied(96, 205, 255, 52)
        } else {
            CONTROL_BG
        };
        let stroke = if is_selected {
            Stroke::new(1.5, ACCENT)
        } else {
            Stroke::new(1.0, STROKE_CONTROL)
        };
        ui.painter().rect_filled(r, CornerRadius::same(4), fill);
        ui.painter()
            .rect_stroke(r, CornerRadius::same(4), stroke, StrokeKind::Inside);
        ui.painter().text(
            r.center(),
            Align2::CENTER_CENTER,
            format!("{}", m.index + 1),
            FontId::new(13.0, FontFamily::Monospace),
            if is_selected {
                TEXT_PRIMARY
            } else {
                TEXT_MUTED
            },
        );
    }
}

fn draw_fluent_card(ui: &mut egui::Ui, title: &str, add_contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(CARD_BG)
        .stroke(Stroke::new(1.0, STROKE_SUBTLE))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).size(14.0).strong().color(TEXT_PRIMARY));
            ui.add_space(12.0);
            add_contents(ui);
        });
}

fn draw_shortcut_row(ui: &mut egui::Ui, keycap: &str, action: &str) {
    ui.horizontal(|ui| {
        egui::Frame::new()
            .fill(CONTROL_BG)
            .stroke(Stroke::new(1.0, STROKE_CONTROL))
            .corner_radius(CornerRadius::same(4))
            .inner_margin(Margin::symmetric(6, 2))
            .show(ui, |ui| {
                ui.label(
                    RichText::new(keycap)
                        .font(FontId::new(11.5, FontFamily::Monospace))
                        .color(TEXT_PRIMARY),
                );
            });
        ui.label(RichText::new(action).size(12.5).color(TEXT_SECONDARY));
    });
    ui.add_space(4.0);
}

/// Launches the interactive Windows 11 Fluent 2 GUI using the best available graphics backend:
/// DirectX 12 / Vulkan / WARP (`wgpu`) when supported, or automatic fallback to the pure-Rust
/// CPU GDI software renderer inside GPU-less Windows RDP sessions and servers.
pub fn run_gui(args: CliArgs) -> Result<()> {
    crate::graphics::run_gui_with_fallback(args)
}
