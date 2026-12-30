use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontFamily, FontId, Margin, Order, Pos2, Rect, RichText,
    Sense, Shadow, Stroke, StrokeKind, TextureHandle, TextureOptions, Vec2, ViewportBuilder,
    ViewportCommand, ViewportId,
};
use ironrdp::input::Scancode;
use tokio::sync::mpsc;
use tracing::info;

use crate::artwork::{
    draw_close_icon, draw_fullscreen_icon, draw_minimize_icon, draw_pin_icon,
    draw_restore_window_icon, draw_scale_mode_icon, draw_signal_bars_icon, load_app_icon,
};
use crate::config::{KeyboardHookMode, RdpConfig, SecurityMode};
use crate::error::{ConnectionErrorCategory, ConnectionErrorInfo};
use crate::input::InputTranslator;
use crate::keyboard_hook;
use crate::monitors::{MonitorInfo, VirtualDesktopBounds};
use crate::renderer::{PendingColorImage, SharedFramebuffer};
use crate::session::SessionCommand;
use crate::software_host::DirectBlitTarget;
use crate::telemetry::SessionTelemetry;
use crate::theme::{
    ACCENT, ACCENT_TEXT, CARD_BG, CONTROL_BG, CONTROL_HOVER, ERR_BG, ERR_BORDER, ERR_TEXT,
    LAYER_BG, LIVE_GREEN, MICA_RAIL, STROKE_CONTROL, STROKE_STRONG, STROKE_SUBTLE, TEXT_MUTED,
    TEXT_PRIMARY, TEXT_SECONDARY,
};

const MAX_RECONNECT_ATTEMPTS: u8 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScalingMode {
    #[default]
    Fit,
    OneToOne,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionWindowStatus {
    Connecting,
    Connected,
    CertificatePrompt {
        expected_fingerprint: Option<String>,
        actual_fingerprint: String,
    },
    Reconnecting {
        attempt: u8,
        max_attempts: u8,
        last_error: ConnectionErrorInfo,
        retry_at: Instant,
    },
    Failed(ConnectionErrorInfo),
}

#[derive(Debug)]
pub enum SessionEvent {
    Connected {
        rtt_ms: u32,
    },
    CertificateUntrusted {
        expected_fingerprint: Option<String>,
        actual_fingerprint: String,
    },
    Disconnected(Option<ConnectionErrorInfo>),
}

/// Outcome returned by `ActiveSessionWindow::render_viewport` so the parent
/// `RdpClientApp` can close, trust a server certificate, or trigger an in-place reconnect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionViewportOutcome {
    KeepOpen,
    Close,
    TrustCertificate(String),
    ReconnectNow,
    RetryWithCredentials { username: String, password: String },
}

#[derive(Debug, Clone, Copy)]
struct FullscreenSettle {
    bounds: VirtualDesktopBounds,
    next_check_at: Instant,
    attempts_left: u8,
}

/// Independent native OS window hosting a single active RDP session.
/// Rendered via `egui::Context::show_viewport_immediate` so the main Devices
/// gallery remains open and usable alongside one or more remote sessions.
pub struct ActiveSessionWindow {
    pub profile_id: String,
    pub viewport_id: ViewportId,
    pub title: String,
    pub status: SessionWindowStatus,
    pub cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    pub framebuffer: Arc<SharedFramebuffer>,
    pub event_rx: mpsc::UnboundedReceiver<SessionEvent>,
    pub active_addr: String,
    pub desktop_width: u16,
    pub desktop_height: u16,
    pub dynamic_resize: bool,
    pub target_monitors: Vec<MonitorInfo>,
    pub target_bounds: Option<VirtualDesktopBounds>,
    pub start_fullscreen: bool,
    /// In-memory session config kept solely for automatic reconnect / post-certificate-trust retry.
    /// Never written to disk.
    pub session_config: RdpConfig,
    pub codec_label: String,
    pub renderer_label: String,
    pub direct_blit_mode: bool,
    pub direct_blit_target: Option<DirectBlitTarget>,
    pub telemetry: Arc<SessionTelemetry>,
    pub pending_outcome: SessionViewportOutcome,

    session_seq: u64,
    hook_toggle_fullscreen: Arc<AtomicBool>,
    hook_capturing_all: bool,
    wake_ui: Option<Arc<dyn Fn() + Send + Sync>>,
    canvas_id: Option<egui::Id>,

    rdp_texture: Option<TextureHandle>,
    translator: InputTranslator,
    prev_modifiers: egui::Modifiers,
    last_pointer_sent: Option<(u16, u16)>,
    is_fullscreen: bool,
    init_window_size: Vec2,
    scaling_mode: ScalingMode,
    saved_window_rect: Option<(Pos2, Vec2)>,
    fullscreen_bar_pinned: bool,
    fullscreen_bar_visible: bool,
    show_connection_info: bool,
    pointer_over_overlay: bool,
    connect_rtt_ms: Option<u32>,
    pending_fullscreen_apply: bool,
    pending_bounds_reapply: Option<FullscreenSettle>,
    was_ever_connected: bool,
    pub reconnect_attempt: u8,
    frame_timestamps: VecDeque<Instant>,
    retry_username: String,
    retry_password: String,
    retry_show_password: bool,
    retry_password_focused: bool,
    retry_validation_error: Option<String>,
    show_error_details: bool,
}

impl ActiveSessionWindow {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_seq: u64,
        profile_id: String,
        display_title: String,
        active_addr: String,
        desktop_width: u16,
        desktop_height: u16,
        dynamic_resize: bool,
        target_monitors: Vec<MonitorInfo>,
        target_bounds: Option<VirtualDesktopBounds>,
        start_fullscreen: bool,
        session_config: RdpConfig,
        cmd_tx: mpsc::UnboundedSender<SessionCommand>,
        framebuffer: Arc<SharedFramebuffer>,
        event_rx: mpsc::UnboundedReceiver<SessionEvent>,
        telemetry: Arc<SessionTelemetry>,
    ) -> Self {
        let viewport_id = ViewportId::from_hash_of(("rdp_session_window", session_seq));
        let codec_label = if session_config.experience.adaptive_gfx {
            "EGFX H.264".to_owned()
        } else if session_config.experience.remotefx {
            "RemoteFX".to_owned()
        } else {
            "Bitmap".to_owned()
        };
        let init_window_size = Vec2::new(
            f32::from(desktop_width).clamp(800.0, 1440.0),
            f32::from(desktop_height).clamp(520.0, 900.0),
        );
        let retry_username = session_config.username.clone();
        Self {
            profile_id,
            viewport_id,
            title: format!("{display_title} — RustRDP"),
            status: SessionWindowStatus::Connecting,
            cmd_tx,
            framebuffer,
            event_rx,
            active_addr,
            desktop_width,
            desktop_height,
            dynamic_resize,
            target_monitors,
            target_bounds,
            start_fullscreen,
            session_config,
            codec_label,
            renderer_label: String::new(),
            direct_blit_mode: false,
            direct_blit_target: None,
            telemetry,
            pending_outcome: SessionViewportOutcome::KeepOpen,
            session_seq,
            hook_toggle_fullscreen: Arc::new(AtomicBool::new(false)),
            hook_capturing_all: false,
            wake_ui: None,
            canvas_id: None,
            rdp_texture: None,
            translator: InputTranslator::default(),
            prev_modifiers: egui::Modifiers::NONE,
            last_pointer_sent: None,
            is_fullscreen: false,
            init_window_size,
            scaling_mode: ScalingMode::Fit,
            saved_window_rect: None,
            fullscreen_bar_pinned: false,
            fullscreen_bar_visible: true,
            show_connection_info: false,
            pointer_over_overlay: false,
            connect_rtt_ms: None,
            pending_fullscreen_apply: false,
            pending_bounds_reapply: None,
            was_ever_connected: false,
            reconnect_attempt: 0,
            frame_timestamps: VecDeque::with_capacity(120),
            retry_username,
            retry_password: String::new(),
            retry_show_password: false,
            retry_password_focused: false,
            retry_validation_error: None,
            show_error_details: false,
        }
    }

    /// Replaces the session channels, framebuffer, and telemetry when reconnecting in-place.
    pub fn attach_reconnection(
        &mut self,
        cmd_tx: mpsc::UnboundedSender<SessionCommand>,
        framebuffer: Arc<SharedFramebuffer>,
        event_rx: mpsc::UnboundedReceiver<SessionEvent>,
        telemetry: Arc<SessionTelemetry>,
    ) {
        self.cmd_tx = cmd_tx;
        self.framebuffer = framebuffer;
        self.event_rx = event_rx;
        self.telemetry = telemetry;
        self.pending_outcome = SessionViewportOutcome::KeepOpen;
        self.status = SessionWindowStatus::Connecting;
    }

    pub fn focus(&self, root_ctx: &egui::Context) {
        root_ctx.send_viewport_cmd_to(self.viewport_id, ViewportCommand::Focus);
    }

    pub fn request_disconnect(&self) {
        keyboard_hook::clear_capture_target(self.session_seq, "disconnect");
        let _ = self.cmd_tx.send(SessionCommand::Disconnect);
    }

    fn release_all_keyboard_input(&mut self, reason: &str) {
        keyboard_hook::clear_capture_target(self.session_seq, reason);
        self.hook_capturing_all = false;
        self.prev_modifiers = egui::Modifiers::NONE;
        let released = self.translator.release_all();
        if !released.is_empty() {
            let _ = self.cmd_tx.send(SessionCommand::Input(released));
        }
    }

    fn sync_keyboard_capture(&mut self, ctx: &egui::Context) {
        let window_focused = ctx.input(|i| i.viewport().focused != Some(false));
        let other_widget_focused = ctx.embed_viewports()
            && !self.is_fullscreen
            && ctx.memory(|m| {
                m.focused()
                    .is_some_and(|id| self.canvas_id.is_none_or(|cid| id != cid))
            });

        if !window_focused {
            self.release_all_keyboard_input("viewport_unfocused");
            return;
        }
        if self.show_connection_info {
            self.release_all_keyboard_input("connection_info");
            return;
        }
        if other_widget_focused {
            self.release_all_keyboard_input("other_widget");
            return;
        }

        let wake = Arc::clone(self.wake_ui.get_or_insert_with(|| {
            let wake_ctx = ctx.clone();
            let vp_id = self.viewport_id;
            Arc::new(move || {
                if wake_ctx.embed_viewports() {
                    wake_ctx.request_repaint();
                } else {
                    wake_ctx.request_repaint_of(vp_id);
                }
            })
        }));

        let capture_os_combos = match self.session_config.resources.keyboard_mode {
            KeyboardHookMode::OnRemote => true,
            KeyboardHookMode::OnlyFullScreen => self.is_fullscreen,
            KeyboardHookMode::OnLocal => false,
        };
        let expected_title = (!ctx.embed_viewports()).then_some(self.title.as_str());
        self.hook_capturing_all = keyboard_hook::sync_capture_target(
            self.session_seq,
            expected_title,
            &self.cmd_tx,
            capture_os_combos,
            &self.hook_toggle_fullscreen,
            wake,
        );
        if self.hook_capturing_all {
            // Drain any stale egui fallback modifiers when hook owns keyboard
            self.prev_modifiers = egui::Modifiers::NONE;
        }
    }

    pub fn exit_fullscreen_if_needed(&mut self, ctx: &egui::Context) {
        if self.is_fullscreen {
            self.set_borderless_fullscreen(ctx, false);
        }
    }

    pub fn is_fullscreen(&self) -> bool {
        self.is_fullscreen || self.pending_fullscreen_apply
    }

    /// Computes a real connection-quality rating (1–4 signal bars) from measured TCP latency
    /// and reconnection stability.
    fn connection_quality(&self) -> (u8, &'static str, Color32) {
        let amber = Color32::from_rgb(245, 185, 66);
        match self.connect_rtt_ms {
            Some(rtt) if rtt < 40 => (4, "Excellent", LIVE_GREEN),
            Some(rtt) if rtt < 100 => (3, "Good", LIVE_GREEN),
            Some(rtt) if rtt < 200 => (2, "Fair", amber),
            Some(_) => (1, "High latency", ERR_TEXT),
            None => (4, "Connected", LIVE_GREEN),
        }
    }

    fn live_codec_label(&self) -> String {
        let detected = self.telemetry.graphics_codec();
        if detected.is_empty() {
            self.codec_label.clone()
        } else {
            detected
        }
    }

    fn security_label(&self) -> &'static str {
        match self.session_config.security {
            SecurityMode::Nla => "TLS + NLA (CredSSP)",
            SecurityMode::Tls => "TLS",
            SecurityMode::Auto => "TLS / NLA",
        }
    }

    /// Polls background session status events. Returns `true` if the window should remain open.
    pub fn poll_events(&mut self) -> bool {
        while let Ok(ev) = self.event_rx.try_recv() {
            match ev {
                SessionEvent::Connected { rtt_ms } => {
                    self.status = SessionWindowStatus::Connected;
                    self.connect_rtt_ms = Some(rtt_ms);
                    self.was_ever_connected = true;
                    self.reconnect_attempt = 0;
                    if self.start_fullscreen && !self.is_fullscreen {
                        self.pending_fullscreen_apply = true;
                    }
                }
                SessionEvent::CertificateUntrusted {
                    expected_fingerprint,
                    actual_fingerprint,
                } => {
                    self.status = SessionWindowStatus::CertificatePrompt {
                        expected_fingerprint,
                        actual_fingerprint,
                    };
                }
                SessionEvent::Disconnected(maybe_err) => match maybe_err {
                    Some(info) => {
                        if self.was_ever_connected
                            && info.is_auto_reconnectable()
                            && self.reconnect_attempt < MAX_RECONNECT_ATTEMPTS
                        {
                            self.reconnect_attempt += 1;
                            const BACKOFF_SECS: [u64; 5] = [2, 4, 8, 12, 16];
                            let delay_secs = BACKOFF_SECS
                                [(self.reconnect_attempt.saturating_sub(1) as usize).min(4)];
                            self.status = SessionWindowStatus::Reconnecting {
                                attempt: self.reconnect_attempt,
                                max_attempts: MAX_RECONNECT_ATTEMPTS,
                                last_error: info,
                                retry_at: Instant::now() + Duration::from_secs(delay_secs),
                            };
                        } else {
                            self.retry_username = self.session_config.username.clone();
                            self.retry_password.clear();
                            self.retry_show_password = false;
                            self.retry_password_focused = false;
                            self.retry_validation_error = None;
                            self.show_error_details = false;
                            self.status = SessionWindowStatus::Failed(info);
                        }
                    }
                    None => {
                        // Clean remote logoff/disconnect closes the session window
                        return false;
                    }
                },
            }
        }
        true
    }

    /// Returns the live rolling frame-update rate over the past 1 second.
    fn current_fps(&mut self) -> usize {
        let cutoff = Instant::now() - Duration::from_secs(1);
        while self.frame_timestamps.front().is_some_and(|t| *t < cutoff) {
            self.frame_timestamps.pop_front();
        }
        self.frame_timestamps.len()
    }

    /// Renders this RDP session inside an independent deferred native OS viewport (`show_viewport_deferred`).
    /// Runs directly on the child window's swapchain without waking or re-rendering the parent Devices gallery.
    pub fn render_deferred_contents(&mut self, ctx: &egui::Context) -> SessionViewportOutcome {
        if self.pending_outcome == SessionViewportOutcome::Close {
            return SessionViewportOutcome::Close;
        }
        if !self.poll_events() {
            return SessionViewportOutcome::Close;
        }
        if ctx.input(|i| i.viewport().close_requested()) {
            info!(addr = %self.active_addr, "RDP session window closed by user");
            self.request_disconnect();
            return SessionViewportOutcome::Close;
        }

        self.process_pending_fullscreen(ctx);

        if !matches!(self.status, SessionWindowStatus::Connected) {
            self.release_all_keyboard_input("non_connected");
        }

        let mut outcome = SessionViewportOutcome::KeepOpen;
        match self.status.clone() {
            SessionWindowStatus::Connecting => {
                let mut keep_open = true;
                self.render_connecting_screen(ctx, &mut keep_open);
                if !keep_open {
                    outcome = SessionViewportOutcome::Close;
                }
            }
            SessionWindowStatus::CertificatePrompt {
                expected_fingerprint,
                actual_fingerprint,
            } => {
                if self.is_fullscreen {
                    self.set_borderless_fullscreen(ctx, false);
                }
                self.render_certificate_screen(
                    ctx,
                    expected_fingerprint.as_deref(),
                    &actual_fingerprint,
                    &mut outcome,
                );
            }
            SessionWindowStatus::Reconnecting {
                attempt,
                max_attempts,
                last_error,
                retry_at,
            } => {
                if self.is_fullscreen {
                    self.set_borderless_fullscreen(ctx, false);
                }
                self.render_reconnecting_screen(
                    ctx,
                    attempt,
                    max_attempts,
                    &last_error,
                    retry_at,
                    &mut outcome,
                );
            }
            SessionWindowStatus::Failed(err) => {
                if self.is_fullscreen {
                    self.set_borderless_fullscreen(ctx, false);
                }
                self.render_error_screen(ctx, &err, &mut outcome);
            }
            SessionWindowStatus::Connected => {
                let mut keep_open = true;
                self.render_active_desktop(ctx, &mut keep_open);
                if !keep_open {
                    outcome = SessionViewportOutcome::Close;
                }
            }
        }
        outcome
    }

    /// Renders this RDP session in embedded mode (CPU direct GDI host).
    pub fn render_viewport(&mut self, root_ctx: &egui::Context) -> SessionViewportOutcome {
        self.direct_blit_target = None;
        let ppp = root_ctx.pixels_per_point().max(1.0);
        let builder = self.build_viewport_builder(ppp);
        let mut outcome = SessionViewportOutcome::KeepOpen;

        root_ctx.show_viewport_immediate(self.viewport_id, builder, |ctx, class| {
            let embedded = class == egui::ViewportClass::Embedded;
            if !embedded && ctx.input(|i| i.viewport().close_requested()) {
                info!(addr = %self.active_addr, "RDP session window closed by user");
                outcome = SessionViewportOutcome::Close;
                return;
            }

            self.process_pending_fullscreen(ctx);

            if embedded {
                self.render_embedded_session(ctx, &mut outcome);
                return;
            }

            if !matches!(self.status, SessionWindowStatus::Connected) {
                self.release_all_keyboard_input("non_connected");
            }

            match self.status.clone() {
                SessionWindowStatus::Connecting => {
                    let mut keep_open = true;
                    self.render_connecting_screen(ctx, &mut keep_open);
                    if !keep_open {
                        outcome = SessionViewportOutcome::Close;
                    }
                }
                SessionWindowStatus::CertificatePrompt {
                    expected_fingerprint,
                    actual_fingerprint,
                } => {
                    if self.is_fullscreen {
                        self.set_borderless_fullscreen(ctx, false);
                    }
                    self.render_certificate_screen(
                        ctx,
                        expected_fingerprint.as_deref(),
                        &actual_fingerprint,
                        &mut outcome,
                    );
                }
                SessionWindowStatus::Reconnecting {
                    attempt,
                    max_attempts,
                    last_error,
                    retry_at,
                } => {
                    if self.is_fullscreen {
                        self.set_borderless_fullscreen(ctx, false);
                    }
                    self.render_reconnecting_screen(
                        ctx,
                        attempt,
                        max_attempts,
                        &last_error,
                        retry_at,
                        &mut outcome,
                    );
                }
                SessionWindowStatus::Failed(err) => {
                    if self.is_fullscreen {
                        self.set_borderless_fullscreen(ctx, false);
                    }
                    self.render_error_screen(ctx, &err, &mut outcome);
                }
                SessionWindowStatus::Connected => {
                    let mut keep_open = true;
                    self.render_active_desktop(ctx, &mut keep_open);
                    if !keep_open {
                        outcome = SessionViewportOutcome::Close;
                    }
                }
            }
        });

        outcome
    }

    pub fn build_viewport_builder(&self, _ppp: f32) -> ViewportBuilder {
        // Keep the ViewportBuilder immutable across frames so parent ROOT repaints
        // never patch/overwrite active borderless fullscreen geometry or trigger recreation.
        ViewportBuilder::default()
            .with_title(&self.title)
            .with_icon(load_app_icon())
            .with_min_inner_size(Vec2::new(640.0, 420.0))
            .with_inner_size(self.init_window_size)
            .with_decorations(true)
            .with_clamp_size_to_monitor_size(false)
    }

    /// Processes deferred borderless fullscreen transitions and verifies that Win32
    /// actually settled on the target monitor bounds after stripping window decorations.
    fn process_pending_fullscreen(&mut self, ctx: &egui::Context) {
        if self.pending_fullscreen_apply {
            self.pending_fullscreen_apply = false;
            self.set_borderless_fullscreen(ctx, true);
            return;
        }

        let Some(mut settle) = self.pending_bounds_reapply else {
            return;
        };
        let now = Instant::now();
        if now < settle.next_check_at {
            ctx.request_repaint_after(settle.next_check_at.saturating_duration_since(now));
            return;
        }

        let b = settle.bounds;
        let ppp = ctx.pixels_per_point().max(1.0);
        let target_pos = Pos2::new(b.left as f32 / ppp, b.top as f32 / ppp);
        let target_size = Vec2::new(b.width as f32 / ppp, b.height as f32 / ppp);
        let (actual_outer, actual_inner) =
            ctx.input(|i| (i.viewport().outer_rect, i.viewport().inner_rect));

        let settled = matches!(
            (actual_outer, actual_inner),
            (Some(o), Some(inn))
                if (o.min.x - target_pos.x).abs() <= 2.0
                    && (o.min.y - target_pos.y).abs() <= 2.0
                    && (inn.width() - target_size.x).abs() <= 2.0
                    && (inn.height() - target_size.y).abs() <= 2.0
        );

        if !settled || settle.attempts_left == 5 {
            ctx.send_viewport_cmd(ViewportCommand::Decorations(false));
            ctx.send_viewport_cmd(ViewportCommand::OuterPosition(target_pos));
            ctx.send_viewport_cmd(ViewportCommand::InnerSize(target_size));
        }

        settle.attempts_left = settle.attempts_left.saturating_sub(1);
        if settle.attempts_left > 0 && (!settled || settle.attempts_left == 4) {
            settle.next_check_at = Instant::now() + Duration::from_millis(60);
            self.pending_bounds_reapply = Some(settle);
            ctx.request_repaint_after(Duration::from_millis(60));
        } else {
            self.pending_bounds_reapply = None;
        }
    }

    /// Toggles **Borderless Windowed Fullscreen** strictly on THIS RDP session viewport,
    /// avoiding `ViewportCommand::Fullscreen(true)` so other open Windows RDP (`mstsc`)
    /// windows and the main Devices gallery window are never disturbed.
    fn set_borderless_fullscreen(&mut self, ctx: &egui::Context, enabled: bool) {
        if self.is_fullscreen == enabled {
            return;
        }

        let ppp = ctx.pixels_per_point().max(1.0);

        if enabled {
            let prev = ctx.input(|i| {
                let outer = i.viewport().outer_rect.map(|r| r.min);
                let inner = i.viewport().inner_rect.map(|r| r.size());
                (outer, inner)
            });
            if let (Some(pos), Some(size)) = prev {
                self.saved_window_rect = Some((pos, size));
            }

            if let Some(b) = self.target_bounds {
                ctx.send_viewport_cmd(ViewportCommand::Maximized(false));
                ctx.send_viewport_cmd(ViewportCommand::Decorations(false));
                ctx.send_viewport_cmd(ViewportCommand::OuterPosition(Pos2::new(
                    b.left as f32 / ppp,
                    b.top as f32 / ppp,
                )));
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(Vec2::new(
                    b.width as f32 / ppp,
                    b.height as f32 / ppp,
                )));
                ctx.send_viewport_cmd(ViewportCommand::Focus);
                // Repeatedly verify & re-snap over up to ~250ms while Windows finishes stripping
                // WS_CAPTION/WS_THICKFRAME on newly opened viewports.
                self.pending_bounds_reapply = Some(FullscreenSettle {
                    bounds: b,
                    next_check_at: Instant::now() + Duration::from_millis(25),
                    attempts_left: 5,
                });
                ctx.request_repaint_after(Duration::from_millis(25));

                if self.target_monitors.len() > 1 {
                    let _ = self
                        .cmd_tx
                        .send(SessionCommand::SetMonitorLayout(self.target_monitors.clone()));
                } else if self.dynamic_resize
                    && (u32::from(self.desktop_width) != b.width
                        || u32::from(self.desktop_height) != b.height)
                {
                    let _ = self.cmd_tx.send(SessionCommand::Resize {
                        width: b.width,
                        height: b.height,
                    });
                }
            } else {
                ctx.send_viewport_cmd(ViewportCommand::Fullscreen(true));
            }

            self.is_fullscreen = true;
            self.fullscreen_bar_visible = true;
        } else {
            self.pending_bounds_reapply = None;
            ctx.send_viewport_cmd(ViewportCommand::Fullscreen(false));
            ctx.send_viewport_cmd(ViewportCommand::Decorations(true));
            if let Some((pos, size)) = self.saved_window_rect.take() {
                ctx.send_viewport_cmd(ViewportCommand::OuterPosition(pos));
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(size));
            } else {
                ctx.send_viewport_cmd(ViewportCommand::OuterPosition(Pos2::new(80.0, 60.0)));
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(Vec2::new(1120.0, 680.0)));
            }
            self.is_fullscreen = false;
            self.fullscreen_bar_visible = false;
        }
    }

    fn render_connecting_screen(&mut self, ctx: &egui::Context, keep_open: &mut bool) {
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(LAYER_BG))
            .show(ctx, |_| {});
        egui::Area::new(egui::Id::new(("rdp_connecting_card", self.viewport_id)))
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                self.render_connecting_card(ui, keep_open);
            });
    }

    fn render_connecting_card(&self, ui: &mut egui::Ui, keep_open: &mut bool) {
        egui::Frame::new()
            .fill(CARD_BG)
            .stroke(Stroke::new(1.0, STROKE_CONTROL))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::same(24))
            .show(ui, |ui| {
                ui.set_width(360.0);
                ui.vertical_centered(|ui| {
                    ui.spinner();
                    ui.add_space(12.0);
                    ui.label(
                        RichText::new(format!("Connecting to {}", self.active_addr))
                            .size(14.5)
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Negotiating TLS and signing in")
                            .size(12.5)
                            .color(TEXT_SECONDARY),
                    );
                    ui.add_space(16.0);
                    if ui
                        .add_sized([96.0, 32.0], egui::Button::new("Cancel"))
                        .clicked()
                    {
                        *keep_open = false;
                    }
                });
            });
    }

    fn render_error_screen(
        &mut self,
        ctx: &egui::Context,
        err: &ConnectionErrorInfo,
        outcome: &mut SessionViewportOutcome,
    ) {
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(LAYER_BG))
            .show(ctx, |_| {});
        egui::Area::new(egui::Id::new(("rdp_error_card", self.viewport_id)))
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                self.render_error_card(ui, err, outcome);
            });
    }

    fn render_error_card(
        &mut self,
        ui: &mut egui::Ui,
        err: &ConnectionErrorInfo,
        outcome: &mut SessionViewportOutcome,
    ) {
        let is_auth = err.category == ConnectionErrorCategory::Authentication;
        egui::Frame::new()
            .fill(CARD_BG)
            .stroke(Stroke::new(1.0, ERR_BORDER))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::same(24))
            .show(ui, |ui| {
                ui.set_width(452.0);
                ui.label(
                    RichText::new(&err.title)
                        .size(17.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(&self.active_addr)
                        .font(FontId::new(12.0, FontFamily::Monospace))
                        .color(TEXT_MUTED),
                );
                ui.add_space(10.0);
                egui::Frame::new()
                    .fill(ERR_BG)
                    .stroke(Stroke::new(1.0, ERR_BORDER))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.add(
                            egui::Label::new(RichText::new(&err.message).size(13.0).color(ERR_TEXT))
                                .wrap(),
                        );
                    });

                if is_auth {
                    ui.add_space(14.0);
                    ui.label(RichText::new("Username").size(12.0).color(TEXT_SECONDARY));
                    ui.add_space(4.0);
                    ui.add_sized(
                        [ui.available_width(), 30.0],
                        egui::TextEdit::singleline(&mut self.retry_username)
                            .hint_text("Administrator"),
                    );

                    ui.add_space(10.0);
                    ui.label(RichText::new("Password").size(12.0).color(TEXT_SECONDARY));
                    ui.add_space(4.0);
                    let mut submit_auth = false;
                    let pw_field_w = (ui.available_width() - 72.0).max(140.0);
                    ui.horizontal(|ui| {
                        let resp = ui.add_sized(
                            [pw_field_w, 30.0],
                            egui::TextEdit::singleline(&mut self.retry_password)
                                .password(!self.retry_show_password)
                                .hint_text("Enter password"),
                        );
                        if !self.retry_password_focused {
                            resp.request_focus();
                            self.retry_password_focused = true;
                        }
                        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            submit_auth = true;
                        }
                        let lbl = if self.retry_show_password {
                            "Hide"
                        } else {
                            "Show"
                        };
                        if ui.add_sized([64.0, 30.0], egui::Button::new(lbl)).clicked() {
                            self.retry_show_password = !self.retry_show_password;
                        }
                    });

                    if let Some(ref val_err) = self.retry_validation_error {
                        ui.add_space(6.0);
                        ui.label(RichText::new(val_err).size(12.0).color(ERR_TEXT));
                    }

                    ui.add_space(16.0);
                    ui.horizontal(|ui| {
                        let try_btn = egui::Button::new(
                            RichText::new("Try again").size(13.0).color(ACCENT_TEXT),
                        )
                        .fill(ACCENT)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(4))
                        .min_size(egui::vec2(116.0, 32.0));
                        if ui.add(try_btn).clicked() || submit_auth {
                            let uname = self.retry_username.trim().to_owned();
                            if uname.is_empty() {
                                self.retry_validation_error =
                                    Some("Username must not be empty.".to_owned());
                            } else {
                                self.retry_validation_error = None;
                                let pw = std::mem::take(&mut self.retry_password);
                                *outcome = SessionViewportOutcome::RetryWithCredentials {
                                    username: uname,
                                    password: pw,
                                };
                            }
                        }
                        ui.add_space(6.0);
                        if ui
                            .add_sized([92.0, 32.0], egui::Button::new("Close"))
                            .clicked()
                        {
                            *outcome = SessionViewportOutcome::Close;
                        }
                    });
                } else {
                    ui.add_space(16.0);
                    ui.horizontal(|ui| {
                        let retry_btn = egui::Button::new(
                            RichText::new("Retry").size(13.0).color(ACCENT_TEXT),
                        )
                        .fill(ACCENT)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(4))
                        .min_size(egui::vec2(112.0, 32.0));
                        if ui.add(retry_btn).clicked() {
                            *outcome = SessionViewportOutcome::ReconnectNow;
                        }
                        ui.add_space(6.0);
                        if ui
                            .add_sized([92.0, 32.0], egui::Button::new("Close"))
                            .clicked()
                        {
                            *outcome = SessionViewportOutcome::Close;
                        }
                    });
                }

                if !err.technical_detail.is_empty() && err.technical_detail != err.message {
                    ui.add_space(10.0);
                    let toggle_lbl = if self.show_error_details {
                        "Hide technical details"
                    } else {
                        "Technical details"
                    };
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(toggle_lbl).size(11.5).color(TEXT_MUTED),
                            )
                            .frame(false),
                        )
                        .clicked()
                    {
                        self.show_error_details = !self.show_error_details;
                    }
                    if self.show_error_details {
                        ui.add_space(4.0);
                        egui::Frame::new()
                            .fill(CONTROL_BG)
                            .stroke(Stroke::new(1.0, STROKE_SUBTLE))
                            .corner_radius(CornerRadius::same(4))
                            .inner_margin(Margin::same(8))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&err.technical_detail)
                                            .font(FontId::new(11.0, FontFamily::Monospace))
                                            .color(TEXT_SECONDARY),
                                    )
                                    .wrap(),
                                );
                            });
                    }
                }
            });
    }

    fn render_certificate_screen(
        &self,
        ctx: &egui::Context,
        expected_fp: Option<&str>,
        actual_fp: &str,
        outcome: &mut SessionViewportOutcome,
    ) {
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(LAYER_BG))
            .show(ctx, |_| {});
        egui::Area::new(egui::Id::new(("rdp_cert_card", self.viewport_id)))
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                self.render_certificate_card(ui, expected_fp, actual_fp, outcome);
            });
    }

    fn render_certificate_card(
        &self,
        ui: &mut egui::Ui,
        expected_fp: Option<&str>,
        actual_fp: &str,
        outcome: &mut SessionViewportOutcome,
    ) {
        let cert_changed = expected_fp.is_some();
        let actual_formatted = format_fingerprint_two_lines(actual_fp);

        egui::Frame::new()
            .fill(CARD_BG)
            .stroke(Stroke::new(
                1.0,
                if cert_changed {
                    ERR_BORDER
                } else {
                    STROKE_CONTROL
                },
            ))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::same(24))
            .show(ui, |ui| {
                ui.set_width(456.0);
                ui.label(
                    RichText::new(if cert_changed {
                        "Server certificate changed"
                    } else {
                        "Verify server certificate"
                    })
                    .size(17.0)
                    .strong()
                    .color(TEXT_PRIMARY),
                );
                ui.add_space(6.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(if cert_changed {
                            format!(
                                "The TLS certificate presented by {} does not match the previously trusted fingerprint. Only continue if the server certificate was intentionally renewed.",
                                self.active_addr
                            )
                        } else {
                            format!(
                                "First connection to {}. Confirm this server's SHA-256 certificate fingerprint before sending your credentials.",
                                self.active_addr
                            )
                        })
                        .size(12.5)
                        .color(if cert_changed { ERR_TEXT } else { TEXT_SECONDARY }),
                    )
                    .wrap(),
                );
                ui.add_space(12.0);
                egui::Frame::new()
                    .fill(if cert_changed { ERR_BG } else { CONTROL_BG })
                    .stroke(Stroke::new(
                        1.0,
                        if cert_changed {
                            ERR_BORDER
                        } else {
                            STROKE_CONTROL
                        },
                    ))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new("SHA-256 fingerprint")
                                .size(11.5)
                                .color(TEXT_MUTED),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(&actual_formatted)
                                .font(FontId::new(11.5, FontFamily::Monospace))
                                .color(TEXT_PRIMARY),
                        );
                        if let Some(prev) = expected_fp {
                            let prev_formatted = format_fingerprint_two_lines(prev);
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new("Previously trusted")
                                    .size(11.5)
                                    .color(TEXT_MUTED),
                            );
                            ui.add_space(2.0);
                            ui.label(
                                RichText::new(prev_formatted)
                                    .font(FontId::new(11.0, FontFamily::Monospace))
                                    .color(TEXT_SECONDARY),
                            );
                        }
                    });
                ui.add_space(16.0);
                ui.horizontal(|ui| {
                    let trust_btn = egui::Button::new(
                        RichText::new("Trust and connect")
                            .size(13.0)
                            .color(ACCENT_TEXT),
                    )
                    .fill(ACCENT)
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(4))
                    .min_size(egui::vec2(144.0, 32.0));
                    if ui.add(trust_btn).clicked() {
                        *outcome =
                            SessionViewportOutcome::TrustCertificate(actual_fp.to_owned());
                    }
                    ui.add_space(6.0);
                    if ui
                        .add_sized([92.0, 32.0], egui::Button::new("Cancel"))
                        .clicked()
                    {
                        *outcome = SessionViewportOutcome::Close;
                    }
                });
            });
    }

    fn render_reconnecting_screen(
        &self,
        ctx: &egui::Context,
        attempt: u8,
        max_attempts: u8,
        last_error: &ConnectionErrorInfo,
        retry_at: Instant,
        outcome: &mut SessionViewportOutcome,
    ) {
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(LAYER_BG))
            .show(ctx, |_| {});
        egui::Area::new(egui::Id::new(("rdp_reconnect_card", self.viewport_id)))
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                self.render_reconnecting_card(
                    ctx,
                    ui,
                    attempt,
                    max_attempts,
                    last_error,
                    retry_at,
                    outcome,
                );
            });
    }

    #[allow(clippy::too_many_arguments)]
    fn render_reconnecting_card(
        &self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        attempt: u8,
        max_attempts: u8,
        last_error: &ConnectionErrorInfo,
        retry_at: Instant,
        outcome: &mut SessionViewportOutcome,
    ) {
        let now = Instant::now();
        if now >= retry_at {
            *outcome = SessionViewportOutcome::ReconnectNow;
            return;
        }
        let secs_left = retry_at.saturating_duration_since(now).as_secs() + 1;
        ctx.request_repaint_after(Duration::from_millis(250));

        egui::Frame::new()
            .fill(CARD_BG)
            .stroke(Stroke::new(1.0, STROKE_CONTROL))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::same(24))
            .show(ui, |ui| {
                ui.set_width(420.0);
                ui.vertical_centered(|ui| {
                    ui.spinner();
                    ui.add_space(12.0);
                    ui.label(
                        RichText::new(format!("Reconnecting to {}", self.active_addr))
                            .size(15.5)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!(
                            "Attempt {attempt} of {max_attempts} · retrying in {secs_left}s"
                        ))
                        .font(FontId::new(12.5, FontFamily::Monospace))
                        .color(ACCENT),
                    );
                    ui.add_space(8.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(&last_error.message)
                                .size(12.0)
                                .color(TEXT_MUTED),
                        )
                        .wrap(),
                    );
                    ui.add_space(16.0);
                    ui.horizontal(|ui| {
                        let retry_btn = egui::Button::new(
                            RichText::new("Reconnect now")
                                .size(13.0)
                                .color(ACCENT_TEXT),
                        )
                        .fill(ACCENT)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(4))
                        .min_size(egui::vec2(126.0, 32.0));
                        if ui.add(retry_btn).clicked() {
                            *outcome = SessionViewportOutcome::ReconnectNow;
                        }
                        ui.add_space(6.0);
                        if ui
                            .add_sized([88.0, 32.0], egui::Button::new("Cancel"))
                            .clicked()
                        {
                            *outcome = SessionViewportOutcome::Close;
                        }
                    });
                });
            });
    }

    /// Renders the session when running inside single-window embedded viewport mode
    /// (used automatically by the pure-Rust CPU GDI software fallback in GPU-less RDP sessions).
    fn render_embedded_session(&mut self, ctx: &egui::Context, outcome: &mut SessionViewportOutcome) {
        if !matches!(self.status, SessionWindowStatus::Connected) {
            self.release_all_keyboard_input("non_connected");
        }
        match self.status.clone() {
            SessionWindowStatus::Connecting => {
                let mut open = true;
                egui::Window::new(&self.title)
                    .id(egui::Id::new(("embedded_rdp_win", self.viewport_id)))
                    .open(&mut open)
                    .collapsible(false)
                    .auto_sized()
                    .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                    .show(ctx, |ui| {
                        let mut keep = true;
                        self.render_connecting_card(ui, &mut keep);
                        if !keep {
                            *outcome = SessionViewportOutcome::Close;
                        }
                    });
                if !open {
                    *outcome = SessionViewportOutcome::Close;
                }
            }
            SessionWindowStatus::CertificatePrompt {
                expected_fingerprint,
                actual_fingerprint,
            } => {
                if self.is_fullscreen {
                    self.set_borderless_fullscreen(ctx, false);
                }
                let mut open = true;
                egui::Window::new(&self.title)
                    .id(egui::Id::new(("embedded_rdp_win", self.viewport_id)))
                    .open(&mut open)
                    .collapsible(false)
                    .auto_sized()
                    .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                    .show(ctx, |ui| {
                        self.render_certificate_card(
                            ui,
                            expected_fingerprint.as_deref(),
                            &actual_fingerprint,
                            outcome,
                        );
                    });
                if !open && *outcome == SessionViewportOutcome::KeepOpen {
                    *outcome = SessionViewportOutcome::Close;
                }
            }
            SessionWindowStatus::Reconnecting {
                attempt,
                max_attempts,
                last_error,
                retry_at,
            } => {
                if self.is_fullscreen {
                    self.set_borderless_fullscreen(ctx, false);
                }
                let mut open = true;
                egui::Window::new(&self.title)
                    .id(egui::Id::new(("embedded_rdp_win", self.viewport_id)))
                    .open(&mut open)
                    .collapsible(false)
                    .auto_sized()
                    .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                    .show(ctx, |ui| {
                        self.render_reconnecting_card(
                            ctx,
                            ui,
                            attempt,
                            max_attempts,
                            &last_error,
                            retry_at,
                            outcome,
                        );
                    });
                if !open && *outcome == SessionViewportOutcome::KeepOpen {
                    *outcome = SessionViewportOutcome::Close;
                }
            }
            SessionWindowStatus::Failed(err) => {
                if self.is_fullscreen {
                    self.set_borderless_fullscreen(ctx, false);
                }
                let mut still_open = true;
                egui::Window::new(&self.title)
                    .id(egui::Id::new(("embedded_rdp_win", self.viewport_id)))
                    .open(&mut still_open)
                    .collapsible(false)
                    .auto_sized()
                    .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                    .show(ctx, |ui| {
                        self.render_error_card(ui, &err, outcome);
                    });
                if !still_open && *outcome == SessionViewportOutcome::KeepOpen {
                    *outcome = SessionViewportOutcome::Close;
                }
            }
            SessionWindowStatus::Connected => {
                self.sync_keyboard_capture(ctx);
                let hook_fs = self.hook_toggle_fullscreen.swap(false, Ordering::AcqRel);
                let toggle_fs_shortcut = hook_fs
                    || ctx.input(|i| {
                        i.key_pressed(egui::Key::F11)
                            || (i.modifiers.ctrl && i.modifiers.alt && i.key_pressed(egui::Key::F))
                    });

                self.upload_pending_framebuffer(ctx);
                self.update_fullscreen_bar_visibility(ctx);
                self.pointer_over_overlay = false;

                let mut toggle_fullscreen = toggle_fs_shortcut;
                let mut should_minimize = false;
                let mut should_disconnect = false;

                if self.is_fullscreen {
                    // In direct-blit CPU mode, keep the CentralPanel frame transparent so
                    // EguiSoftwareRender does not paint an 8 MB black quad over the direct GDI blit.
                    let panel_frame = if self.direct_blit_mode {
                        egui::Frame::NONE
                    } else {
                        egui::Frame::NONE.fill(Color32::BLACK)
                    };
                    egui::CentralPanel::default()
                        .frame(panel_frame)
                        .show(ctx, |ui| {
                            self.render_desktop_canvas(
                                ctx,
                                ui,
                                toggle_fs_shortcut,
                                &mut toggle_fullscreen,
                                &mut should_minimize,
                                &mut should_disconnect,
                            );
                        });
                } else {
                    let mut window_open = true;
                    egui::Window::new(&self.title)
                        .id(egui::Id::new(("embedded_rdp_win", self.viewport_id)))
                        .open(&mut window_open)
                        .collapsible(false)
                        .resizable(true)
                        .default_size(Vec2::new(960.0, 600.0))
                        .min_size(Vec2::new(480.0, 320.0))
                        .frame(
                            egui::Frame::window(&ctx.style())
                                .fill(Color32::BLACK)
                                .inner_margin(Margin::ZERO),
                        )
                        .show(ctx, |ui| {
                            egui::Frame::new()
                                .fill(MICA_RAIL)
                                .stroke(Stroke::new(1.0, STROKE_SUBTLE))
                                .inner_margin(Margin::symmetric(8, 4))
                                .show(ui, |ui| {
                                    self.render_session_toolbar_row(
                                        ctx,
                                        ui,
                                        &mut toggle_fullscreen,
                                        &mut should_minimize,
                                        &mut should_disconnect,
                                    );
                                });
                            self.render_desktop_canvas(
                                ctx,
                                ui,
                                toggle_fs_shortcut,
                                &mut toggle_fullscreen,
                                &mut should_minimize,
                                &mut should_disconnect,
                            );
                        });
                    if !window_open {
                        should_disconnect = true;
                    }
                }

                if should_minimize {
                    self.show_connection_info = false;
                    self.release_all_keyboard_input("minimize");
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
                }
                if toggle_fullscreen {
                    self.show_connection_info = false;
                    self.set_borderless_fullscreen(ctx, !self.is_fullscreen);
                }
                if should_disconnect {
                    self.show_connection_info = false;
                    self.request_disconnect();
                    if self.is_fullscreen {
                        self.set_borderless_fullscreen(ctx, false);
                    }
                    *outcome = SessionViewportOutcome::Close;
                }
            }
        }
    }

    fn render_session_toolbar_row(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        toggle_fullscreen: &mut bool,
        should_minimize: &mut bool,
        should_disconnect: &mut bool,
    ) {
        let fps = self.current_fps();
        let (bars, quality_label, quality_color) = self.connection_quality();
        let codec = self.live_codec_label();
        let audio = self.telemetry.audio_status();
        let rtt_suffix = self
            .connect_rtt_ms
            .map(|ms| format!(" ({ms} ms)"))
            .unwrap_or_default();
        let quality_tooltip = format!(
            "Connection quality: {quality_label}{rtt_suffix}\n{}×{} · {fps} fps · {codec}\nAudio: {audio}\nClick for connection details",
            self.desktop_width, self.desktop_height
        );
        let mut signal_anchor: Option<Pos2> = None;

        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;

            let sig_resp = toolbar_icon_button(
                ui,
                self.show_connection_info,
                false,
                &quality_tooltip,
                |painter, rect, _| {
                    draw_signal_bars_icon(
                        painter,
                        rect,
                        bars,
                        quality_color,
                        Color32::from_rgba_unmultiplied(255, 255, 255, 44),
                    );
                },
            );
            signal_anchor = Some(Pos2::new(sig_resp.rect.left(), sig_resp.rect.bottom() + 6.0));
            if sig_resp.clicked() {
                self.show_connection_info = !self.show_connection_info;
            }

            ui.add_space(4.0);
            ui.label(
                RichText::new(&self.active_addr)
                    .font(FontId::new(12.5, FontFamily::Monospace))
                    .color(TEXT_PRIMARY),
            );
            ui.add_space(4.0);
            let live_codec = self.live_codec_label();
            ui.label(
                RichText::new(format!(
                    "{}×{} · {} fps · {}",
                    self.desktop_width, self.desktop_height, fps, live_codec
                ))
                .font(FontId::new(11.5, FontFamily::Monospace))
                .color(TEXT_MUTED),
            );
            if self.target_monitors.len() > 1 {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!("· {} monitors", self.target_monitors.len()))
                        .size(11.5)
                        .color(ACCENT),
                );
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;

                // Close / Disconnect icon button (native Windows 11 red hover)
                if toolbar_icon_button(ui, false, true, "Disconnect", draw_close_icon).clicked() {
                    *should_disconnect = true;
                }

                // Enter full screen icon button
                if toolbar_icon_button(
                    ui,
                    false,
                    false,
                    "Full screen (F11)",
                    draw_fullscreen_icon,
                )
                .clicked()
                {
                    *toggle_fullscreen = true;
                }

                // Minimize icon button
                if toolbar_icon_button(ui, false, false, "Minimize", draw_minimize_icon).clicked() {
                    *should_minimize = true;
                }

                draw_toolbar_divider(ui);

                // Fit / 1:1 scaling icon toggle
                let one_to_one = self.scaling_mode == ScalingMode::OneToOne;
                let scale_tip = if one_to_one {
                    "Scaling: 1:1 native pixels (click to fit window)"
                } else {
                    "Scaling: Fit to window (click for 1:1 native pixels)"
                };
                if toolbar_icon_button(ui, one_to_one, false, scale_tip, |painter, rect, col| {
                    draw_scale_mode_icon(painter, rect, one_to_one, col);
                })
                .clicked()
                {
                    self.scaling_mode = if one_to_one {
                        ScalingMode::Fit
                    } else {
                        ScalingMode::OneToOne
                    };
                }
            });
        });

        if self.show_connection_info {
            if let Some(anchor) = signal_anchor {
                let (pop_hovered, _) = self.render_connection_info_popover(ctx, anchor, fps);
                if pop_hovered {
                    self.pointer_over_overlay = true;
                }
            }
        }
    }

    fn use_direct_blit(&self) -> bool {
        self.direct_blit_mode
            && (self.is_fullscreen
                || (self.scaling_mode != ScalingMode::OneToOne && !self.show_connection_info))
    }

    fn upload_pending_framebuffer(&mut self, ctx: &egui::Context) {
        if self.use_direct_blit() {
            // Direct GDI fast-path: zero ColorImage allocation, zero egui TextureHandle upload!
            let (w, h) = self.framebuffer.dimensions();
            if w > 0 && h > 0 {
                self.desktop_width = w;
                self.desktop_height = h;
                if self.framebuffer.has_pending_update() {
                    self.frame_timestamps.push_back(Instant::now());
                }
            }
            return;
        }

        // Use NEAREST filtering in fullscreen / 1:1 native resolution; LINEAR when scaled on GPU.
        let tex_opts = if ctx.embed_viewports()
            || self.is_fullscreen
            || self.scaling_mode == ScalingMode::OneToOne
        {
            TextureOptions::NEAREST
        } else {
            TextureOptions::LINEAR
        };

        // Upload at most ONE coalesced dirty-rect or full frame per VSync.
        // Single-pass conversion straight from SharedFramebuffer avoids scratch copies.
        match self.framebuffer.take_pending_color_image() {
            PendingColorImage::Full {
                width,
                height,
                image,
            } => {
                self.frame_timestamps.push_back(Instant::now());
                self.desktop_width = width;
                self.desktop_height = height;
                match self.rdp_texture.as_mut() {
                    Some(tex) => tex.set(image, tex_opts),
                    None => {
                        self.rdp_texture = Some(ctx.load_texture(
                            format!("rdp_fb_{:?}", self.viewport_id),
                            image,
                            tex_opts,
                        ));
                    }
                }
            }
            PendingColorImage::Partial { x, y, image } => {
                if let Some(tex) = self.rdp_texture.as_mut() {
                    self.frame_timestamps.push_back(Instant::now());
                    tex.set_partial([x, y], image, tex_opts);
                }
            }
            PendingColorImage::None => {}
        }
    }

    fn update_fullscreen_bar_visibility(&mut self, ctx: &egui::Context) {
        let pointer_pos = ctx.input(|i| i.pointer.hover_pos());
        if self.is_fullscreen {
            if let Some(pos) = pointer_pos {
                if pos.y <= 10.0 {
                    self.fullscreen_bar_visible = true;
                } else if !self.fullscreen_bar_pinned && !self.show_connection_info && pos.y > 48.0
                {
                    self.fullscreen_bar_visible = false;
                }
            }
        }
    }

    fn render_desktop_canvas(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        toggle_fs_shortcut: bool,
        toggle_fullscreen: &mut bool,
        should_minimize: &mut bool,
        should_disconnect: &mut bool,
    ) {
        let mut pointer_over_fs_bar = false;

        if self.use_direct_blit() {
            let (fb_w, fb_h) = self.framebuffer.dimensions();
            if fb_w == 0 || fb_h == 0 {
                ui.centered_and_justified(|ui| {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new("Waiting for initial remote frame")
                                .size(13.0)
                                .color(TEXT_SECONDARY),
                        );
                    });
                });
                return;
            }

            let tex_size = Vec2::new(f32::from(fb_w), f32::from(fb_h));
            let avail = ui.available_size();
            let scale = (avail.x / tex_size.x).min(avail.y / tex_size.y).max(0.01);
            let draw_size = tex_size * scale;

            let (rect, response) = ui.allocate_exact_size(avail, Sense::click_and_drag());
            self.canvas_id = Some(response.id);
            let image_rect = Rect::from_center_size(rect.center(), draw_size);

            if response.clicked() || response.hovered() {
                response.request_focus();
            }

            let mut overlay_rect_pts = None;
            if self.is_fullscreen {
                let bar = self.render_fullscreen_bar(ctx);
                pointer_over_fs_bar = bar.hovered;
                overlay_rect_pts = bar.overlay_rect_pts;
                if bar.clicked_disconnect {
                    *should_disconnect = true;
                }
                if bar.clicked_windowed {
                    *toggle_fullscreen = true;
                }
                if bar.clicked_minimize {
                    *should_minimize = true;
                }
            }

            if response.clicked() && !pointer_over_fs_bar && !self.pointer_over_overlay {
                self.show_connection_info = false;
            }

            self.direct_blit_target = Some(DirectBlitTarget {
                framebuffer: Arc::clone(&self.framebuffer),
                image_rect_pts: image_rect,
                is_fullscreen: self.is_fullscreen,
                overlay_rect_pts,
            });

            if !pointer_over_fs_bar && !self.pointer_over_overlay {
                self.forward_input_events(
                    ctx,
                    image_rect,
                    tex_size,
                    response.has_focus(),
                    toggle_fs_shortcut,
                );
            }
            return;
        }

        let Some(tex) = self.rdp_texture.as_ref() else {
            ui.centered_and_justified(|ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("Waiting for initial remote frame")
                            .size(13.0)
                            .color(TEXT_SECONDARY),
                    );
                });
            });
            return;
        };

        let tex_id = tex.id();
        let tex_size = tex.size_vec2();
        let one_to_one = !self.is_fullscreen && self.scaling_mode == ScalingMode::OneToOne;

        let (image_rect, has_focus, canvas_clicked) = if one_to_one {
            let ppp = ctx.pixels_per_point().max(1.0);
            let native_pts = tex_size / ppp;
            let mut out_rect = Rect::NOTHING;
            let mut out_focus = false;
            let mut out_clicked = false;
            let mut out_id = None;
            egui::ScrollArea::both()
                .id_salt(("rdp_scroll", self.viewport_id))
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let (rect, response) =
                        ui.allocate_exact_size(native_pts, Sense::click_and_drag());
                    ui.painter().image(
                        tex_id,
                        rect,
                        Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                    if response.clicked() || response.hovered() {
                        response.request_focus();
                    }
                    out_id = Some(response.id);
                    out_rect = rect;
                    out_focus = response.has_focus();
                    out_clicked = response.clicked();
                });
            self.canvas_id = out_id;
            (out_rect, out_focus, out_clicked)
        } else {
            let avail = ui.available_size();
            let scale = (avail.x / tex_size.x).min(avail.y / tex_size.y).max(0.01);
            let draw_size = tex_size * scale;

            let (rect, response) = ui.allocate_exact_size(avail, Sense::click_and_drag());
            self.canvas_id = Some(response.id);
            let image_rect = Rect::from_center_size(rect.center(), draw_size);

            ui.painter().image(
                tex_id,
                image_rect,
                Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );

            if response.clicked() || response.hovered() {
                response.request_focus();
            }
            (image_rect, response.has_focus(), response.clicked())
        };

        if self.is_fullscreen {
            let bar = self.render_fullscreen_bar(ctx);
            pointer_over_fs_bar = bar.hovered;
            if bar.clicked_disconnect {
                *should_disconnect = true;
            }
            if bar.clicked_windowed {
                *toggle_fullscreen = true;
            }
            if bar.clicked_minimize {
                *should_minimize = true;
            }
        }

        if canvas_clicked && !pointer_over_fs_bar && !self.pointer_over_overlay {
            self.show_connection_info = false;
        }

        if !pointer_over_fs_bar && !self.pointer_over_overlay {
            self.forward_input_events(ctx, image_rect, tex_size, has_focus, toggle_fs_shortcut);
        }
    }

    fn render_active_desktop(&mut self, ctx: &egui::Context, keep_open: &mut bool) {
        self.sync_keyboard_capture(ctx);
        let hook_fs = self.hook_toggle_fullscreen.swap(false, Ordering::AcqRel);
        let toggle_fs_shortcut = hook_fs
            || ctx.input(|i| {
                i.key_pressed(egui::Key::F11)
                    || (i.modifiers.ctrl && i.modifiers.alt && i.key_pressed(egui::Key::F))
            });
        if toggle_fs_shortcut {
            self.show_connection_info = false;
            self.set_borderless_fullscreen(ctx, !self.is_fullscreen);
        }

        let mut toggle_fullscreen = false;
        let mut should_minimize = false;
        let mut should_disconnect = false;
        self.pointer_over_overlay = false;

        if !self.is_fullscreen {
            egui::TopBottomPanel::top("rdp_win_bar")
                .exact_height(36.0)
                .frame(
                    egui::Frame::new()
                        .fill(MICA_RAIL)
                        .stroke(Stroke::new(1.0, STROKE_SUBTLE))
                        .inner_margin(Margin::symmetric(8, 4)),
                )
                .show(ctx, |ui| {
                    self.render_session_toolbar_row(
                        ctx,
                        ui,
                        &mut toggle_fullscreen,
                        &mut should_minimize,
                        &mut should_disconnect,
                    );
                });
        }

        self.upload_pending_framebuffer(ctx);
        self.update_fullscreen_bar_visibility(ctx);

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(Color32::BLACK))
            .show(ctx, |ui| {
                self.render_desktop_canvas(
                    ctx,
                    ui,
                    toggle_fs_shortcut,
                    &mut toggle_fullscreen,
                    &mut should_minimize,
                    &mut should_disconnect,
                );
            });

        if should_minimize {
            self.show_connection_info = false;
            self.release_all_keyboard_input("minimize");
            ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
        }
        if toggle_fullscreen {
            self.show_connection_info = false;
            self.set_borderless_fullscreen(ctx, !self.is_fullscreen);
        }
        if should_disconnect {
            self.show_connection_info = false;
            self.request_disconnect();
            *keep_open = false;
        }
    }

    fn render_fullscreen_bar(&mut self, ctx: &egui::Context) -> FullscreenBarResult {
        let mut result = FullscreenBarResult::default();

        let show_bar =
            self.fullscreen_bar_pinned || self.fullscreen_bar_visible || self.show_connection_info;
        if !show_bar {
            if self.direct_blit_mode {
                // Keep zero egui primitives over the fullscreen direct-blit desktop;
                // moving pointer to y <= 10px automatically reveals the floating bar.
                return result;
            }
            egui::Area::new(egui::Id::new(("rdp_fs_handle", self.viewport_id)))
                .anchor(Align2::CENTER_TOP, egui::vec2(0.0, 0.0))
                .order(Order::Foreground)
                .show(ctx, |ui| {
                    let (rect, resp) =
                        ui.allocate_exact_size(egui::vec2(96.0, 8.0), Sense::hover());
                    let bar_rect = Rect::from_center_size(
                        Pos2::new(rect.center().x, 2.0),
                        egui::vec2(72.0, 3.0),
                    );
                    ui.painter().rect_filled(
                        bar_rect,
                        CornerRadius::same(2),
                        Color32::from_rgba_unmultiplied(255, 255, 255, 72),
                    );
                    if resp.hovered() {
                        self.fullscreen_bar_visible = true;
                        result.hovered = true;
                    }
                });
            return result;
        }

        let fps = self.current_fps();
        let (bars, quality_label, quality_color) = self.connection_quality();
        let codec = self.live_codec_label();
        let audio = self.telemetry.audio_status();
        let rtt_suffix = self
            .connect_rtt_ms
            .map(|ms| format!(" ({ms} ms)"))
            .unwrap_or_default();
        let quality_tooltip = format!(
            "Connection quality: {quality_label}{rtt_suffix}\n{}×{} · {fps} fps · {codec}\nAudio: {audio}\nClick for connection details",
            self.desktop_width, self.desktop_height
        );
        let mut signal_anchor: Option<Pos2> = None;

        let area_resp = egui::Area::new(egui::Id::new(("rdp_fs_bar", self.viewport_id)))
            .anchor(Align2::CENTER_TOP, egui::vec2(0.0, 0.0))
            .order(Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(CARD_BG)
                    .stroke(Stroke::new(1.0, STROKE_STRONG))
                    .corner_radius(CornerRadius {
                        nw: 0,
                        ne: 0,
                        sw: 8,
                        se: 8,
                    })
                    .shadow(Shadow {
                        offset: [0, 6],
                        blur: 16,
                        spread: 0,
                        color: Color32::from_black_alpha(130),
                    })
                    .inner_margin(Margin::symmetric(8, 4))
                    .show(ui, |ui| {
                        ui.horizontal_centered(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;

                            // 1. Pin icon button (Windows RDP connection bar left anchor)
                            let pinned = self.fullscreen_bar_pinned;
                            let pin_tip = if pinned {
                                "Unpin connection bar"
                            } else {
                                "Pin connection bar"
                            };
                            if toolbar_icon_button(ui, pinned, false, pin_tip, |painter, rect, col| {
                                draw_pin_icon(painter, rect, pinned, col);
                            })
                            .clicked()
                            {
                                self.fullscreen_bar_pinned = !self.fullscreen_bar_pinned;
                            }

                            // 2. Connection quality 4-bar signal icon
                            let sig_resp = toolbar_icon_button(
                                ui,
                                self.show_connection_info,
                                false,
                                &quality_tooltip,
                                |painter, rect, _| {
                                    draw_signal_bars_icon(
                                        painter,
                                        rect,
                                        bars,
                                        quality_color,
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 44),
                                    );
                                },
                            );
                            signal_anchor =
                                Some(Pos2::new(sig_resp.rect.left(), sig_resp.rect.bottom() + 8.0));
                            if sig_resp.clicked() {
                                self.show_connection_info = !self.show_connection_info;
                            }

                            ui.add_space(6.0);

                            // 3. Quiet centered server address
                            ui.label(
                                RichText::new(&self.active_addr)
                                    .font(FontId::new(12.0, FontFamily::Monospace))
                                    .color(TEXT_PRIMARY),
                            );
                            if self.target_monitors.len() > 1 {
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(format!("· {} displays", self.target_monitors.len()))
                                        .size(11.5)
                                        .color(ACCENT),
                                );
                            }

                            ui.add_space(6.0);
                            draw_toolbar_divider(ui);

                            // 4. Minimize icon button
                            if toolbar_icon_button(ui, false, false, "Minimize", draw_minimize_icon)
                                .clicked()
                            {
                                result.clicked_minimize = true;
                            }

                            // 5. Restore down / Windowed icon button
                            if toolbar_icon_button(
                                ui,
                                false,
                                false,
                                "Restore down (F11)",
                                draw_restore_window_icon,
                            )
                            .clicked()
                            {
                                result.clicked_windowed = true;
                            }

                            // 6. Close / Disconnect icon button (native Windows 11 red hover)
                            if toolbar_icon_button(ui, false, true, "Disconnect", draw_close_icon)
                                .clicked()
                            {
                                result.clicked_disconnect = true;
                            }
                        });
                    });
            });

        let bar_rect = area_resp.response.rect;
        if area_resp.response.hovered() || area_resp.response.contains_pointer() {
            result.hovered = true;
        }

        // Expand overlay damage rect to cover bar shadow + hover tooltips right below the bar
        let mut combined_overlay = Rect::from_min_max(
            Pos2::new((bar_rect.min.x - 48.0).max(0.0), 0.0),
            Pos2::new(bar_rect.max.x + 48.0, bar_rect.max.y + 68.0),
        );

        if self.show_connection_info {
            if let Some(anchor) = signal_anchor {
                let (pop_hovered, pop_rect) =
                    self.render_connection_info_popover(ctx, anchor, fps);
                if pop_hovered {
                    result.hovered = true;
                }
                let padded_pop = pop_rect.expand(18.0);
                combined_overlay = combined_overlay.union(padded_pop);
            }
        }

        result.overlay_rect_pts = Some(combined_overlay);
        result
    }

    fn render_connection_info_popover(
        &mut self,
        ctx: &egui::Context,
        anchor: Pos2,
        fps: usize,
    ) -> (bool, Rect) {
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.show_connection_info = false;
            return (false, Rect::NOTHING);
        }

        let (bars, quality_label, quality_color) = self.connection_quality();
        let latency_text = self
            .connect_rtt_ms
            .map(|ms| format!("{ms} ms"))
            .unwrap_or_else(|| "—".to_owned());
        let codec = self.live_codec_label();
        let raw_audio = self.telemetry.audio_status();
        let wave_packets = self.telemetry.wave_packets();
        let audio_status = if wave_packets > 0 {
            format!("{raw_audio} ({wave_packets} pkts)")
        } else {
            raw_audio
        };
        let security = self.security_label();

        let resp = egui::Area::new(egui::Id::new(("rdp_conn_info_pop", self.viewport_id)))
            .fixed_pos(anchor)
            .order(Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(CARD_BG)
                    .stroke(Stroke::new(1.0, STROKE_STRONG))
                    .corner_radius(CornerRadius::same(8))
                    .shadow(Shadow {
                        offset: [0, 8],
                        blur: 20,
                        spread: 0,
                        color: Color32::from_black_alpha(150),
                    })
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(256.0);
                        ui.horizontal(|ui| {
                            let (sig_r, _) =
                                ui.allocate_exact_size(egui::vec2(18.0, 16.0), Sense::hover());
                            draw_signal_bars_icon(
                                ui.painter(),
                                sig_r,
                                bars,
                                quality_color,
                                Color32::from_rgba_unmultiplied(255, 255, 255, 44),
                            );
                            ui.label(
                                RichText::new("Connection quality")
                                    .size(13.0)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        RichText::new(quality_label)
                                            .size(12.0)
                                            .color(quality_color),
                                    );
                                },
                            );
                        });
                        ui.add_space(8.0);
                        ui.separator();
                        ui.add_space(6.0);

                        info_kv_row(ui, "Server", &self.active_addr, true);
                        info_kv_row(ui, "Latency", &latency_text, true);
                        info_kv_row(
                            ui,
                            "Resolution",
                            &format!("{}×{}", self.desktop_width, self.desktop_height),
                            true,
                        );
                        info_kv_row(ui, "Frame rate", &format!("{fps} fps"), true);
                        info_kv_row(ui, "Codec", &codec, false);
                        info_kv_row(ui, "Audio", &audio_status, false);
                        info_kv_row(ui, "Keyboard", keyboard_hook::capture_mode_status(), false);
                        info_kv_row(ui, "Security", security, false);
                        if !self.renderer_label.is_empty() {
                            let short_renderer = self
                                .renderer_label
                                .split(" (")
                                .next()
                                .unwrap_or(&self.renderer_label);
                            info_kv_row(ui, "Renderer", short_renderer, false);
                        }
                        if self.target_monitors.len() > 1 {
                            info_kv_row(
                                ui,
                                "Displays",
                                &format!("{} monitors", self.target_monitors.len()),
                                true,
                            );
                        }
                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("Send Ctrl+Alt+Del")
                                            .size(12.0)
                                            .color(TEXT_PRIMARY),
                                    )
                                    .fill(CONTROL_BG)
                                    .stroke(Stroke::new(1.0, STROKE_CONTROL))
                                    .corner_radius(CornerRadius::same(4)),
                                )
                                .on_hover_text("Send Secure Attention Sequence (Ctrl+Alt+End)")
                                .clicked()
                            {
                                let _ = self.cmd_tx.send(SessionCommand::Input(
                                    keyboard_hook::build_ctrl_alt_del_sequence(),
                                ));
                                self.show_connection_info = false;
                            }
                        });
                    });
            });

        let hovered = resp.response.hovered() || resp.response.contains_pointer();
        (hovered, resp.response.rect)
    }

    fn sync_modifiers(
        &mut self,
        target: egui::Modifiers,
        pending: &mut Vec<ironrdp::pdu::input::fast_path::FastPathInputEvent>,
    ) {
        if target.shift != self.prev_modifiers.shift {
            pending.extend(
                self.translator
                    .on_modifier(Scancode::from_u8(false, 0x2A), target.shift),
            );
        }
        if target.ctrl != self.prev_modifiers.ctrl {
            pending.extend(
                self.translator
                    .on_modifier(Scancode::from_u8(false, 0x1D), target.ctrl),
            );
        }
        if target.alt != self.prev_modifiers.alt {
            pending.extend(
                self.translator
                    .on_modifier(Scancode::from_u8(false, 0x38), target.alt),
            );
        }
        if target.command != self.prev_modifiers.command {
            pending.extend(
                self.translator
                    .on_modifier(Scancode::from_u8(true, 0x5B), target.command),
            );
        }
        self.prev_modifiers = target;
    }

    fn emit_ctrl_chord(
        &mut self,
        key: egui::Key,
        pending: &mut Vec<ironrdp::pdu::input::fast_path::FastPathInputEvent>,
    ) {
        let was_ctrl = self.prev_modifiers.ctrl;
        if !was_ctrl {
            pending.extend(
                self.translator
                    .on_modifier(Scancode::from_u8(false, 0x1D), true),
            );
            self.prev_modifiers.ctrl = true;
        }
        pending.extend(self.translator.on_key(key, true));
        pending.extend(self.translator.on_key(key, false));
        if !was_ctrl {
            pending.extend(
                self.translator
                    .on_modifier(Scancode::from_u8(false, 0x1D), false),
            );
            self.prev_modifiers.ctrl = false;
        }
    }

    fn forward_input_events(
        &mut self,
        ctx: &egui::Context,
        image_rect: Rect,
        tex_size: Vec2,
        has_focus: bool,
        skip_fullscreen_keys: bool,
    ) {
        let mut pending = Vec::new();
        let mut coalesced_move: Option<(u16, u16)> = None;
        let events = ctx.input(|i| i.events.clone());
        let modifiers = ctx.input(|i| i.modifiers);
        let wheel_active = has_focus || self.is_fullscreen || !ctx.wants_keyboard_input();
        let keyboard_active = !self.hook_capturing_all && wheel_active;

        // Always sync modifier state BEFORE key events so combos (Ctrl+A, Alt+F4, Shift+Tab, etc.)
        // arrive on the remote PC with the modifier already held down.
        if keyboard_active && modifiers != self.prev_modifiers {
            self.sync_modifiers(modifiers, &mut pending);
        }

        for ev in events {
            match ev {
                egui::Event::PointerMoved(pos) => {
                    if let Some((rx, ry)) = map_pointer(pos, image_rect, tex_size) {
                        coalesced_move = Some((rx, ry));
                    }
                }
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    ..
                } => {
                    if let Some((rx, ry)) = map_pointer(pos, image_rect, tex_size) {
                        coalesced_move = None;
                        self.last_pointer_sent = Some((rx, ry));
                        pending.extend(self.translator.on_cursor_moved(rx, ry));
                        pending.extend(self.translator.on_mouse_button(button, pressed));
                    }
                }
                egui::Event::MouseWheel { unit, delta, .. } => {
                    if wheel_active {
                        pending.extend(self.translator.on_mouse_wheel(unit, delta));
                    }
                }
                // `egui-winit` intercepts Ctrl+C / Ctrl+V / Ctrl+X as Copy / Paste / Cut events
                // instead of `Event::Key`; forward them explicitly as Ctrl+C / Ctrl+V / Ctrl+X!
                egui::Event::Copy => {
                    if keyboard_active {
                        self.emit_ctrl_chord(egui::Key::C, &mut pending);
                    }
                }
                egui::Event::Cut => {
                    if keyboard_active {
                        self.emit_ctrl_chord(egui::Key::X, &mut pending);
                    }
                }
                egui::Event::Paste(_) => {
                    if keyboard_active {
                        // Flush any just-copied local clipboard text over CLIPRDR before sending Ctrl+V
                        let _ = self.cmd_tx.send(SessionCommand::SyncClipboardNow);
                        self.emit_ctrl_chord(egui::Key::V, &mut pending);
                    }
                }
                egui::Event::Key {
                    key,
                    physical_key,
                    pressed,
                    modifiers: ev_mods,
                    ..
                } => {
                    let raw_effective = physical_key.unwrap_or(key);
                    let effective_key =
                        if ev_mods.ctrl && ev_mods.alt && raw_effective == egui::Key::End {
                            egui::Key::Delete
                        } else {
                            raw_effective
                        };
                    if skip_fullscreen_keys
                        && (effective_key == egui::Key::F11 || effective_key == egui::Key::F)
                    {
                        continue;
                    }
                    if keyboard_active {
                        if ev_mods != self.prev_modifiers {
                            self.sync_modifiers(ev_mods, &mut pending);
                        }
                        if pressed && ev_mods.ctrl && effective_key == egui::Key::V {
                            let _ = self.cmd_tx.send(SessionCommand::SyncClipboardNow);
                        }
                        pending.extend(self.translator.on_key(effective_key, pressed));
                    }
                }
                _ => {}
            }
        }

        if let Some((rx, ry)) = coalesced_move {
            if self.last_pointer_sent != Some((rx, ry)) {
                self.last_pointer_sent = Some((rx, ry));
                pending.extend(self.translator.on_cursor_moved(rx, ry));
            }
        }

        if keyboard_active && modifiers != self.prev_modifiers {
            self.sync_modifiers(modifiers, &mut pending);
        }

        if !pending.is_empty() {
            let _ = self.cmd_tx.send(SessionCommand::Input(pending));
        }
    }
}

fn map_pointer(pos: Pos2, image_rect: Rect, tex_size: Vec2) -> Option<(u16, u16)> {
    if !image_rect.contains(pos) || image_rect.width() <= 0.0 || image_rect.height() <= 0.0 {
        return None;
    }
    let norm_x = (pos.x - image_rect.min.x) / image_rect.width();
    let norm_y = (pos.y - image_rect.min.y) / image_rect.height();
    let x = (norm_x * tex_size.x)
        .round()
        .clamp(0.0, (tex_size.x - 1.0).max(0.0)) as u16;
    let y = (norm_y * tex_size.y)
        .round()
        .clamp(0.0, (tex_size.y - 1.0).max(0.0)) as u16;
    Some((x, y))
}

/// Splits a 32-byte colon-separated SHA-256 fingerprint into two balanced 16-byte lines
/// so it fits cleanly inside dialog cards without horizontal overflow.
fn format_fingerprint_two_lines(fp: &str) -> String {
    let pairs: Vec<&str> = fp.split(':').collect();
    if pairs.len() == 32 {
        format!("{}\n{}", pairs[..16].join(":"), pairs[16..].join(":"))
    } else {
        fp.to_owned()
    }
}

#[derive(Default)]
struct FullscreenBarResult {
    hovered: bool,
    clicked_disconnect: bool,
    clicked_windowed: bool,
    clicked_minimize: bool,
    overlay_rect_pts: Option<Rect>,
}

/// Uniform 28×24 Fluent 2 icon-only button for the RDP connection bar.
fn toolbar_icon_button(
    ui: &mut egui::Ui,
    active: bool,
    is_close_danger: bool,
    tooltip: &str,
    paint_icon: impl FnOnce(&egui::Painter, Rect, Color32),
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(28.0, 24.0), Sense::click());
    let hovered = resp.hovered();
    let pressed = resp.is_pointer_button_down_on();

    let (fill, stroke, icon_color) = if is_close_danger && (hovered || pressed) {
        let red = if pressed {
            Color32::from_rgb(168, 35, 24)
        } else {
            Color32::from_rgb(196, 43, 28)
        };
        (red, Stroke::NONE, Color32::WHITE)
    } else if active {
        let bg = if hovered { CONTROL_HOVER } else { CONTROL_BG };
        (bg, Stroke::new(1.0, ACCENT), ACCENT)
    } else if pressed {
        (CONTROL_BG, Stroke::new(1.0, STROKE_CONTROL), TEXT_PRIMARY)
    } else if hovered {
        (CONTROL_HOVER, Stroke::new(1.0, STROKE_SUBTLE), TEXT_PRIMARY)
    } else {
        (Color32::TRANSPARENT, Stroke::NONE, TEXT_SECONDARY)
    };

    if fill != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, CornerRadius::same(4), fill);
    }
    if stroke != Stroke::NONE {
        ui.painter()
            .rect_stroke(rect, CornerRadius::same(4), stroke, StrokeKind::Inside);
    }

    let icon_rect = Rect::from_center_size(rect.center(), egui::vec2(16.0, 16.0));
    paint_icon(ui.painter(), icon_rect, icon_color);

    resp.on_hover_text(tooltip)
}

fn draw_toolbar_divider(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(7.0, 20.0), Sense::hover());
    let x = rect.center().x;
    ui.painter().line_segment(
        [
            Pos2::new(x, rect.top() + 3.0),
            Pos2::new(x, rect.bottom() - 3.0),
        ],
        Stroke::new(1.0, STROKE_SUBTLE),
    );
}

fn info_kv_row(ui: &mut egui::Ui, label: &str, value: &str, monospace: bool) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(label).size(12.0).color(TEXT_MUTED));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let mut rt = RichText::new(value).color(TEXT_PRIMARY);
            rt = if monospace {
                rt.font(FontId::new(12.0, FontFamily::Monospace))
            } else {
                rt.size(12.0)
            };
            ui.label(rt);
        });
    });
    ui.add_space(3.0);
}

impl Drop for ActiveSessionWindow {
    fn drop(&mut self) {
        keyboard_hook::clear_capture_target(self.session_seq, "drop");
    }
}
