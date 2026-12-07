use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align2, Color32, ColorImage, CornerRadius, FontFamily, FontId, Margin, Order, Pos2, Rect,
    RichText, Sense, Shadow, Stroke, TextureHandle, TextureOptions, Vec2, ViewportBuilder,
    ViewportCommand, ViewportId,
};
use ironrdp::input::Scancode;
use tokio::sync::mpsc;
use tracing::info;

use crate::artwork::load_app_icon;
use crate::config::RdpConfig;
use crate::input::InputTranslator;
use crate::monitors::{MonitorInfo, VirtualDesktopBounds};
use crate::renderer::{PendingGpuUpload, SharedFramebuffer};
use crate::session::SessionCommand;
use crate::software_host::DirectBlitTarget;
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
        last_error: String,
        retry_at: Instant,
    },
    Failed(String),
}

#[derive(Debug)]
pub enum SessionEvent {
    Connected,
    CertificateUntrusted {
        expected_fingerprint: Option<String>,
        actual_fingerprint: String,
    },
    Disconnected(Option<String>),
}

/// Outcome returned by `ActiveSessionWindow::render_viewport` so the parent
/// `RdpClientApp` can close, trust a server certificate, or trigger an in-place reconnect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionViewportOutcome {
    KeepOpen,
    Close,
    TrustCertificate(String),
    ReconnectNow,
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
    pub direct_blit_mode: bool,
    pub direct_blit_target: Option<DirectBlitTarget>,
    pub pending_outcome: SessionViewportOutcome,

    rdp_texture: Option<TextureHandle>,
    upload_scratch: Vec<u8>,
    translator: InputTranslator,
    prev_modifiers: egui::Modifiers,
    last_pointer_sent: Option<(u16, u16)>,
    is_fullscreen: bool,
    scaling_mode: ScalingMode,
    saved_window_rect: Option<(Pos2, Vec2)>,
    fullscreen_bar_pinned: bool,
    fullscreen_bar_visible: bool,
    pending_fullscreen_apply: bool,
    pending_bounds_reapply: Option<VirtualDesktopBounds>,
    was_ever_connected: bool,
    reconnect_attempt: u8,
    frame_timestamps: VecDeque<Instant>,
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
    ) -> Self {
        let viewport_id = ViewportId::from_hash_of(("rdp_session_window", session_seq));
        let codec_label = if session_config.experience.remotefx {
            "RemoteFX".to_owned()
        } else {
            "Bitmap".to_owned()
        };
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
            direct_blit_mode: false,
            direct_blit_target: None,
            pending_outcome: SessionViewportOutcome::KeepOpen,
            rdp_texture: None,
            upload_scratch: Vec::new(),
            translator: InputTranslator::default(),
            prev_modifiers: egui::Modifiers::NONE,
            last_pointer_sent: None,
            is_fullscreen: false,
            scaling_mode: ScalingMode::Fit,
            saved_window_rect: None,
            fullscreen_bar_pinned: false,
            fullscreen_bar_visible: true,
            pending_fullscreen_apply: false,
            pending_bounds_reapply: None,
            was_ever_connected: false,
            reconnect_attempt: 0,
            frame_timestamps: VecDeque::with_capacity(120),
        }
    }

    /// Replaces the session channels and framebuffer when reconnecting in-place.
    pub fn attach_reconnection(
        &mut self,
        cmd_tx: mpsc::UnboundedSender<SessionCommand>,
        framebuffer: Arc<SharedFramebuffer>,
        event_rx: mpsc::UnboundedReceiver<SessionEvent>,
    ) {
        self.cmd_tx = cmd_tx;
        self.framebuffer = framebuffer;
        self.event_rx = event_rx;
        self.status = SessionWindowStatus::Connecting;
    }

    pub fn focus(&self, root_ctx: &egui::Context) {
        root_ctx.send_viewport_cmd_to(self.viewport_id, ViewportCommand::Focus);
    }

    pub fn is_fullscreen(&self) -> bool {
        self.is_fullscreen || self.pending_fullscreen_apply
    }

    /// Polls background session status events. Returns `true` if the window should remain open.
    pub fn poll_events(&mut self) -> bool {
        while let Ok(ev) = self.event_rx.try_recv() {
            match ev {
                SessionEvent::Connected => {
                    self.status = SessionWindowStatus::Connected;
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
                    Some(err) => {
                        if self.was_ever_connected && self.reconnect_attempt < MAX_RECONNECT_ATTEMPTS
                        {
                            self.reconnect_attempt += 1;
                            const BACKOFF_SECS: [u64; 5] = [2, 4, 8, 12, 16];
                            let delay_secs = BACKOFF_SECS
                                [(self.reconnect_attempt.saturating_sub(1) as usize).min(4)];
                            self.status = SessionWindowStatus::Reconnecting {
                                attempt: self.reconnect_attempt,
                                max_attempts: MAX_RECONNECT_ATTEMPTS,
                                last_error: err,
                                retry_at: Instant::now() + Duration::from_secs(delay_secs),
                            };
                        } else {
                            self.status = SessionWindowStatus::Failed(err);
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
        if !self.poll_events() {
            return SessionViewportOutcome::Close;
        }
        if ctx.input(|i| i.viewport().close_requested()) {
            info!(addr = %self.active_addr, "RDP session window closed by user");
            return SessionViewportOutcome::Close;
        }

        if self.pending_fullscreen_apply {
            self.pending_fullscreen_apply = false;
            self.set_borderless_fullscreen(ctx, true);
        } else if let Some(b) = self.pending_bounds_reapply.take() {
            let ppp = ctx.pixels_per_point().max(1.0);
            ctx.send_viewport_cmd(ViewportCommand::OuterPosition(Pos2::new(
                b.left as f32 / ppp,
                b.top as f32 / ppp,
            )));
            ctx.send_viewport_cmd(ViewportCommand::InnerSize(Vec2::new(
                b.width as f32 / ppp,
                b.height as f32 / ppp,
            )));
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
                let mut keep_open = true;
                self.render_error_screen(ctx, &err, &mut keep_open);
                if !keep_open {
                    outcome = SessionViewportOutcome::Close;
                }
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

            if self.pending_fullscreen_apply {
                self.pending_fullscreen_apply = false;
                self.set_borderless_fullscreen(ctx, true);
            } else if let Some(b) = self.pending_bounds_reapply.take() {
                // Re-apply OuterPosition + InnerSize one frame after Decorations(false)
                // so Windows finishes removing WS_CAPTION/WS_THICKFRAME and snaps cleanly over the taskbar.
                let ppp = ctx.pixels_per_point().max(1.0);
                ctx.send_viewport_cmd(ViewportCommand::OuterPosition(Pos2::new(
                    b.left as f32 / ppp,
                    b.top as f32 / ppp,
                )));
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(Vec2::new(
                    b.width as f32 / ppp,
                    b.height as f32 / ppp,
                )));
            }

            if embedded {
                self.render_embedded_session(ctx, &mut outcome);
                return;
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
                    let mut keep_open = true;
                    self.render_error_screen(ctx, &err, &mut keep_open);
                    if !keep_open {
                        outcome = SessionViewportOutcome::Close;
                    }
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

    pub fn build_viewport_builder(&self, ppp: f32) -> ViewportBuilder {
        let mut builder = ViewportBuilder::default()
            .with_title(&self.title)
            .with_icon(load_app_icon())
            .with_min_inner_size(Vec2::new(640.0, 420.0));

        if self.is_fullscreen {
            builder = builder.with_decorations(false);
            if let Some(b) = self.target_bounds {
                builder = builder
                    .with_position(Pos2::new(b.left as f32 / ppp, b.top as f32 / ppp))
                    .with_inner_size(Vec2::new(b.width as f32 / ppp, b.height as f32 / ppp));
            }
        } else {
            let init_w = (f32::from(self.desktop_width) / ppp).clamp(800.0, 1440.0);
            let init_h = (f32::from(self.desktop_height) / ppp).clamp(520.0, 900.0);
            builder = builder
                .with_decorations(true)
                .with_inner_size(Vec2::new(init_w, init_h));
        }

        builder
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
                ctx.send_viewport_cmd(ViewportCommand::Decorations(false));
                ctx.send_viewport_cmd(ViewportCommand::OuterPosition(Pos2::new(
                    b.left as f32 / ppp,
                    b.top as f32 / ppp,
                )));
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(Vec2::new(
                    b.width as f32 / ppp,
                    b.height as f32 / ppp,
                )));
                // Schedule a one-frame re-snap after Windows strips the titlebar frame
                self.pending_bounds_reapply = Some(b);
                ctx.request_repaint();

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
            }

            self.is_fullscreen = true;
            self.fullscreen_bar_visible = true;
        } else {
            self.pending_bounds_reapply = None;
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

    fn render_error_screen(&mut self, ctx: &egui::Context, err: &str, keep_open: &mut bool) {
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(LAYER_BG))
            .show(ctx, |_| {});
        egui::Area::new(egui::Id::new(("rdp_error_card", self.viewport_id)))
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                self.render_error_card(ui, err, keep_open);
            });
    }

    fn render_error_card(&self, ui: &mut egui::Ui, err: &str, keep_open: &mut bool) {
        egui::Frame::new()
            .fill(CARD_BG)
            .stroke(Stroke::new(1.0, ERR_BORDER))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::same(24))
            .show(ui, |ui| {
                ui.set_width(440.0);
                ui.label(
                    RichText::new("Connection ended")
                        .size(17.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(8.0);
                egui::Frame::new()
                    .fill(ERR_BG)
                    .stroke(Stroke::new(1.0, ERR_BORDER))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.add(egui::Label::new(RichText::new(err).size(13.0).color(ERR_TEXT)).wrap());
                    });
                ui.add_space(16.0);
                let close_btn = egui::Button::new(
                    RichText::new("Close window").size(13.0).color(ACCENT_TEXT),
                )
                .fill(ACCENT)
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(4))
                .min_size(egui::vec2(120.0, 32.0));
                if ui.add(close_btn).clicked() {
                    *keep_open = false;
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
        last_error: &str,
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
        last_error: &str,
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
                        egui::Label::new(RichText::new(last_error).size(12.0).color(TEXT_MUTED))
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
                let mut keep = true;
                egui::Window::new(&self.title)
                    .id(egui::Id::new(("embedded_rdp_win", self.viewport_id)))
                    .open(&mut still_open)
                    .collapsible(false)
                    .auto_sized()
                    .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                    .show(ctx, |ui| {
                        self.render_error_card(ui, &err, &mut keep);
                    });
                if !still_open || !keep {
                    *outcome = SessionViewportOutcome::Close;
                }
            }
            SessionWindowStatus::Connected => {
                let toggle_fs_shortcut = ctx.input(|i| {
                    i.key_pressed(egui::Key::F11)
                        || (i.modifiers.ctrl && i.modifiers.alt && i.key_pressed(egui::Key::F))
                });

                self.upload_pending_framebuffer(ctx);
                self.update_fullscreen_bar_visibility(ctx);

                let mut toggle_fullscreen = toggle_fs_shortcut;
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
                                .inner_margin(Margin::symmetric(12, 6))
                                .show(ui, |ui| {
                                    self.render_session_toolbar_row(
                                        ui,
                                        &mut toggle_fullscreen,
                                        &mut should_disconnect,
                                    );
                                });
                            self.render_desktop_canvas(
                                ctx,
                                ui,
                                toggle_fs_shortcut,
                                &mut toggle_fullscreen,
                                &mut should_disconnect,
                            );
                        });
                    if !window_open {
                        should_disconnect = true;
                    }
                }

                if toggle_fullscreen {
                    self.set_borderless_fullscreen(ctx, !self.is_fullscreen);
                }
                if should_disconnect {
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
        ui: &mut egui::Ui,
        toggle_fullscreen: &mut bool,
        should_disconnect: &mut bool,
    ) {
        let fps = self.current_fps();
        ui.horizontal_centered(|ui| {
            let (dot_r, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), Sense::hover());
            ui.painter().circle_filled(dot_r.center(), 4.0, LIVE_GREEN);

            ui.label(
                RichText::new(&self.active_addr)
                    .font(FontId::new(12.5, FontFamily::Monospace))
                    .color(TEXT_PRIMARY),
            );
            ui.label(
                RichText::new(format!(
                    "{}×{}  ·  {} fps  ·  {}",
                    self.desktop_width, self.desktop_height, fps, self.codec_label
                ))
                .font(FontId::new(11.5, FontFamily::Monospace))
                .color(TEXT_MUTED),
            );
            if self.target_monitors.len() > 1 {
                ui.label(
                    RichText::new(format!("{} monitors", self.target_monitors.len()))
                        .size(12.0)
                        .color(ACCENT),
                );
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add(
                        egui::Button::new(RichText::new("Disconnect").size(12.0).color(ERR_TEXT))
                            .fill(ERR_BG)
                            .stroke(Stroke::new(1.0, ERR_BORDER))
                            .corner_radius(CornerRadius::same(4)),
                    )
                    .clicked()
                {
                    *should_disconnect = true;
                }

                if ui
                    .add(
                        egui::Button::new(RichText::new("Full screen").size(12.0))
                            .corner_radius(CornerRadius::same(4)),
                    )
                    .clicked()
                {
                    *toggle_fullscreen = true;
                }

                let scale_label = match self.scaling_mode {
                    ScalingMode::Fit => "Fit",
                    ScalingMode::OneToOne => "1:1",
                };
                if ui
                    .add(
                        egui::Button::new(RichText::new(scale_label).size(12.0))
                            .corner_radius(CornerRadius::same(4)),
                    )
                    .on_hover_text("Toggle between fit-to-window scaling and native 1:1 scrollable pixels")
                    .clicked()
                {
                    self.scaling_mode = match self.scaling_mode {
                        ScalingMode::Fit => ScalingMode::OneToOne,
                        ScalingMode::OneToOne => ScalingMode::Fit,
                    };
                }
            });
        });
    }

    fn use_direct_blit(&self) -> bool {
        self.direct_blit_mode
            && (self.is_fullscreen || self.scaling_mode != ScalingMode::OneToOne)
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
        // RDP framebuffers are always 100% opaque (A=255), so `from_rgba_premultiplied`
        // skips expensive per-pixel sRGB/alpha premultiplication on CPU.
        match self.framebuffer.take_pending_upload(&mut self.upload_scratch) {
            PendingGpuUpload::Full { width, height } => {
                self.frame_timestamps.push_back(Instant::now());
                self.desktop_width = width;
                self.desktop_height = height;
                let image = ColorImage::from_rgba_premultiplied(
                    [usize::from(width), usize::from(height)],
                    &self.upload_scratch,
                );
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
            PendingGpuUpload::Partial(rect) => {
                if let Some(tex) = self.rdp_texture.as_mut() {
                    self.frame_timestamps.push_back(Instant::now());
                    let patch = ColorImage::from_rgba_premultiplied(
                        [rect.width, rect.height],
                        &self.upload_scratch,
                    );
                    tex.set_partial([rect.x, rect.y], patch, tex_opts);
                }
            }
            PendingGpuUpload::None => {}
        }
    }

    fn update_fullscreen_bar_visibility(&mut self, ctx: &egui::Context) {
        let pointer_pos = ctx.input(|i| i.pointer.hover_pos());
        if self.is_fullscreen {
            if let Some(pos) = pointer_pos {
                if pos.y <= 10.0 {
                    self.fullscreen_bar_visible = true;
                } else if !self.fullscreen_bar_pinned && pos.y > 48.0 {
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
            let image_rect = Rect::from_center_size(rect.center(), draw_size);

            if response.clicked() || response.hovered() {
                response.request_focus();
            }

            let has_top_overlay =
                self.is_fullscreen && (self.fullscreen_bar_pinned || self.fullscreen_bar_visible);
            if self.is_fullscreen {
                let (hovered, bar_disc, bar_win) = self.render_fullscreen_bar(ctx);
                pointer_over_fs_bar = hovered;
                if bar_disc {
                    *should_disconnect = true;
                }
                if bar_win {
                    *toggle_fullscreen = true;
                }
            }

            self.direct_blit_target = Some(DirectBlitTarget {
                framebuffer: Arc::clone(&self.framebuffer),
                image_rect_pts: image_rect,
                is_fullscreen: self.is_fullscreen,
                has_top_overlay,
            });

            if !pointer_over_fs_bar {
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

        let (image_rect, has_focus) = if one_to_one {
            let ppp = ctx.pixels_per_point().max(1.0);
            let native_pts = tex_size / ppp;
            let mut out_rect = Rect::NOTHING;
            let mut out_focus = false;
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
                    out_rect = rect;
                    out_focus = response.has_focus();
                });
            (out_rect, out_focus)
        } else {
            let avail = ui.available_size();
            let scale = (avail.x / tex_size.x).min(avail.y / tex_size.y).max(0.01);
            let draw_size = tex_size * scale;

            let (rect, response) = ui.allocate_exact_size(avail, Sense::click_and_drag());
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
            (image_rect, response.has_focus())
        };

        if self.is_fullscreen {
            let (hovered, bar_disc, bar_win) = self.render_fullscreen_bar(ctx);
            pointer_over_fs_bar = hovered;
            if bar_disc {
                *should_disconnect = true;
            }
            if bar_win {
                *toggle_fullscreen = true;
            }
        }

        if !pointer_over_fs_bar {
            self.forward_input_events(ctx, image_rect, tex_size, has_focus, toggle_fs_shortcut);
        }
    }

    fn render_active_desktop(&mut self, ctx: &egui::Context, keep_open: &mut bool) {
        let toggle_fs_shortcut = ctx.input(|i| {
            i.key_pressed(egui::Key::F11)
                || (i.modifiers.ctrl && i.modifiers.alt && i.key_pressed(egui::Key::F))
        });
        if toggle_fs_shortcut {
            self.set_borderless_fullscreen(ctx, !self.is_fullscreen);
        }

        let mut toggle_fullscreen = false;
        let mut should_disconnect = false;

        if !self.is_fullscreen {
            egui::TopBottomPanel::top("rdp_win_bar")
                .exact_height(38.0)
                .frame(
                    egui::Frame::new()
                        .fill(MICA_RAIL)
                        .stroke(Stroke::new(1.0, STROKE_SUBTLE))
                        .inner_margin(Margin::symmetric(12, 4)),
                )
                .show(ctx, |ui| {
                    self.render_session_toolbar_row(
                        ui,
                        &mut toggle_fullscreen,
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
                    &mut should_disconnect,
                );
            });

        if toggle_fullscreen {
            self.set_borderless_fullscreen(ctx, !self.is_fullscreen);
        }
        if should_disconnect {
            *keep_open = false;
        }
    }

    fn render_fullscreen_bar(&mut self, ctx: &egui::Context) -> (bool, bool, bool) {
        let mut hovered = false;
        let mut clicked_disconnect = false;
        let mut clicked_windowed = false;

        let show_bar = self.fullscreen_bar_pinned || self.fullscreen_bar_visible;
        if !show_bar {
            if self.direct_blit_mode {
                // Keep zero egui primitives over the fullscreen direct-blit desktop;
                // moving pointer to y <= 10px automatically reveals the floating bar.
                return (false, false, false);
            }
            egui::Area::new(egui::Id::new(("rdp_fs_handle", self.viewport_id)))
                .anchor(Align2::CENTER_TOP, egui::vec2(0.0, 0.0))
                .order(Order::Tooltip)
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
                        hovered = true;
                    }
                });
            return (hovered, false, false);
        }

        let area_resp = egui::Area::new(egui::Id::new(("rdp_fs_bar", self.viewport_id)))
            .anchor(Align2::CENTER_TOP, egui::vec2(0.0, 0.0))
            .order(Order::Tooltip)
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
                        blur: 18,
                        spread: 0,
                        color: Color32::from_black_alpha(130),
                    })
                    .inner_margin(Margin::symmetric(12, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let pin_label = if self.fullscreen_bar_pinned {
                                "Pinned"
                            } else {
                                "Pin"
                            };
                            let mut pin_btn = egui::Button::new(
                                RichText::new(pin_label).size(12.0).color(
                                    if self.fullscreen_bar_pinned {
                                        TEXT_PRIMARY
                                    } else {
                                        TEXT_SECONDARY
                                    },
                                ),
                            )
                            .corner_radius(CornerRadius::same(4));
                            if self.fullscreen_bar_pinned {
                                pin_btn = pin_btn
                                    .fill(CONTROL_HOVER)
                                    .stroke(Stroke::new(1.0, ACCENT));
                            }
                            if ui.add(pin_btn).clicked() {
                                self.fullscreen_bar_pinned = !self.fullscreen_bar_pinned;
                            }

                            ui.add_space(6.0);
                            let (dot_r, _) =
                                ui.allocate_exact_size(egui::vec2(10.0, 10.0), Sense::hover());
                            ui.painter().circle_filled(dot_r.center(), 4.0, LIVE_GREEN);

                            ui.label(
                                RichText::new(&self.active_addr)
                                    .font(FontId::new(12.0, FontFamily::Monospace))
                                    .color(TEXT_PRIMARY),
                            );
                            if self.target_monitors.len() > 1 {
                                ui.label(
                                    RichText::new(format!(
                                        "{} monitors",
                                        self.target_monitors.len()
                                    ))
                                    .size(11.5)
                                    .color(ACCENT),
                                );
                            }

                            ui.add_space(10.0);

                            if ui
                                .add(
                                    egui::Button::new(RichText::new("Windowed").size(12.0))
                                        .corner_radius(CornerRadius::same(4)),
                                )
                                .clicked()
                            {
                                clicked_windowed = true;
                            }

                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("Disconnect").size(12.0).color(ERR_TEXT),
                                    )
                                    .fill(ERR_BG)
                                    .stroke(Stroke::new(1.0, ERR_BORDER))
                                    .corner_radius(CornerRadius::same(4)),
                                )
                                .clicked()
                            {
                                clicked_disconnect = true;
                            }
                        });
                    });
            });

        if area_resp.response.hovered() || area_resp.response.contains_pointer() {
            hovered = true;
        }

        (hovered, clicked_disconnect, clicked_windowed)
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
        let keyboard_active = has_focus || self.is_fullscreen || !ctx.wants_keyboard_input();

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
                egui::Event::MouseWheel { delta, .. } => {
                    if keyboard_active {
                        pending.extend(self.translator.on_mouse_wheel(delta));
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
                    let effective_key = physical_key.unwrap_or(key);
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
