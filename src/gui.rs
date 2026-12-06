use eframe::egui::{
    self, Align2, Color32, ColorImage, CornerRadius, FontFamily, FontId, Margin, Order, Pos2, Rect,
    RichText, Sense, Shadow, Stroke, TextureHandle, TextureOptions, Vec2, ViewportCommand,
};
use ironrdp::input::Scancode;
use tokio::sync::mpsc;
use tracing::{error, info};

use crate::clipboard::NativeClipboardHost;
use crate::config::{
    AudioMode, BandwidthPreset, CliArgs, ColorDepth, ExperienceConfig, LocalResourcesConfig,
    RdpConfig, SecurityMode,
};
use crate::connector::connect_rdp;
use crate::error::Result;
use crate::input::InputTranslator;
use crate::renderer::{ChannelFramebufferSink, FrameUpdate};
use crate::session::{run_active_session, SessionCommand};
use crate::storage::{self, SavedSession};

// Unslop Graphite Dark Neutral Ramp + One Intentional Accent
const BG_RAIL: Color32 = Color32::from_rgb(15, 15, 16); // #0F0F10
const BG_WORKSPACE: Color32 = Color32::from_rgb(20, 20, 21); // #141415
const BG_CARD: Color32 = Color32::from_rgb(25, 25, 27); // #19191B
const BG_RAISED: Color32 = Color32::from_rgb(35, 35, 37); // #232325
const BG_HOVER: Color32 = Color32::from_rgb(44, 44, 48); // #2C2C30
const TEXT_PRIMARY: Color32 = Color32::from_rgb(237, 237, 237); // #EDEDED
const TEXT_SECONDARY: Color32 = Color32::from_rgb(161, 161, 166); // #A1A1A6
const TEXT_MUTED: Color32 = Color32::from_rgb(133, 133, 139); // #85858B
const HAIRLINE: Color32 = Color32::from_rgba_premultiplied(237, 237, 237, 20); // ~8%
const HAIRLINE_STRONG: Color32 = Color32::from_rgba_premultiplied(237, 237, 237, 40); // ~16%
const ACCENT_SELECT: Color32 = Color32::from_rgb(59, 130, 246);
const SEMANTIC_LIVE: Color32 = Color32::from_rgb(76, 195, 138); // #4CC38A
const SEMANTIC_WARN: Color32 = Color32::from_rgb(229, 168, 72);
const SEMANTIC_ERR_BG: Color32 = Color32::from_rgb(42, 22, 24);
const SEMANTIC_ERR_BORDER: Color32 = Color32::from_rgb(127, 43, 49);
const SEMANTIC_ERR_TEXT: Color32 = Color32::from_rgb(242, 184, 188);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LauncherTab {
    General,
    Display,
    LocalResources,
    Experience,
}

impl LauncherTab {
    fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Display => "Display",
            Self::LocalResources => "Local resources",
            Self::Experience => "Experience",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConnectionStatus {
    Disconnected,
    Connecting,
    Connected,
    Failed(String),
}

#[derive(Debug)]
enum SessionEvent {
    Connected,
    Disconnected(Option<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolutionPreset {
    Hd720,
    Hd900,
    Fhd1080,
    FitMonitor,
    Custom,
}

struct ConnectionForm {
    host: String,
    port_text: String,
    username: String,
    password: String,
    show_password: bool,
    domain: String,
    width_text: String,
    height_text: String,
    preset: ResolutionPreset,
    color_depth: ColorDepth,
    security: SecurityMode,
    start_fullscreen: bool,
    bandwidth: BandwidthPreset,
    experience: ExperienceConfig,
    resources: LocalResourcesConfig,
}

impl ConnectionForm {
    fn from_cli_and_saved(args: &CliArgs, saved: Option<SavedSession>) -> Self {
        let mut form = if let Some(s) = saved {
            let preset = if s.fit_monitor {
                ResolutionPreset::FitMonitor
            } else {
                match (s.width, s.height) {
                    (1280, 720) => ResolutionPreset::Hd720,
                    (1600, 900) => ResolutionPreset::Hd900,
                    (1920, 1080) => ResolutionPreset::Fhd1080,
                    _ => ResolutionPreset::Custom,
                }
            };

            Self {
                host: s.host,
                port_text: s.port.to_string(),
                username: s.username,
                password: String::new(),
                show_password: false,
                domain: s.domain,
                width_text: s.width.to_string(),
                height_text: s.height.to_string(),
                preset,
                color_depth: s.color_depth,
                security: s.security,
                start_fullscreen: s.start_fullscreen,
                bandwidth: s.bandwidth,
                experience: s.experience,
                resources: s.resources,
            }
        } else {
            Self {
                host: String::new(),
                port_text: args.port.to_string(),
                username: String::new(),
                password: String::new(),
                show_password: false,
                domain: String::new(),
                width_text: args.width.to_string(),
                height_text: args.height.to_string(),
                preset: ResolutionPreset::Hd720,
                color_depth: args.bandwidth.recommended_color_depth(),
                security: args.security,
                start_fullscreen: args.fullscreen,
                bandwidth: args.bandwidth,
                experience: args.bandwidth.experience_defaults(),
                resources: LocalResourcesConfig::default(),
            }
        };

        if let Some(ref host) = args.host {
            form.host = host.clone();
        }
        if args.port != 3389 {
            form.port_text = args.port.to_string();
        }
        if let Some(ref username) = args.username {
            form.username = username.clone();
        }
        if let Some(ref password) = args.password {
            form.password = password.clone();
        }
        if let Some(ref domain) = args.domain {
            form.domain = domain.clone();
        }
        if args.fullscreen {
            form.start_fullscreen = true;
            form.preset = ResolutionPreset::FitMonitor;
        }

        form
    }

    fn apply_preset(&mut self, preset: ResolutionPreset, monitor_px: Option<(u16, u16)>) {
        self.preset = preset;
        match preset {
            ResolutionPreset::Hd720 => {
                self.width_text = "1280".to_owned();
                self.height_text = "720".to_owned();
            }
            ResolutionPreset::Hd900 => {
                self.width_text = "1600".to_owned();
                self.height_text = "900".to_owned();
            }
            ResolutionPreset::Fhd1080 => {
                self.width_text = "1920".to_owned();
                self.height_text = "1080".to_owned();
            }
            ResolutionPreset::FitMonitor => {
                let (w, h) = monitor_px.unwrap_or((1920, 1080));
                self.width_text = w.to_string();
                self.height_text = h.to_string();
            }
            ResolutionPreset::Custom => {}
        }
    }

    fn apply_bandwidth(&mut self, preset: BandwidthPreset) {
        self.bandwidth = preset;
        if preset != BandwidthPreset::Custom {
            self.experience = preset.experience_defaults();
            self.color_depth = preset.recommended_color_depth();
        }
    }

    fn sync_monitor_dimensions(&mut self, monitor_px: Option<(u16, u16)>) {
        if (self.preset == ResolutionPreset::FitMonitor || self.start_fullscreen)
            && let Some((w, h)) = monitor_px
        {
            self.width_text = w.to_string();
            self.height_text = h.to_string();
        }
    }

    fn to_config(&self, monitor_px: Option<(u16, u16)>) -> Result<RdpConfig> {
        let default_port: u16 = self.port_text.trim().parse().map_err(|_| {
            crate::error::RdpClientError::Config(format!(
                "invalid port '{}'",
                self.port_text.trim()
            ))
        })?;

        let (width, height) =
            if self.start_fullscreen || self.preset == ResolutionPreset::FitMonitor {
                monitor_px.unwrap_or((1920, 1080))
            } else {
                let w: u16 = self.width_text.trim().parse().map_err(|_| {
                    crate::error::RdpClientError::Config(format!(
                        "invalid width '{}'",
                        self.width_text.trim()
                    ))
                })?;
                let h: u16 = self.height_text.trim().parse().map_err(|_| {
                    crate::error::RdpClientError::Config(format!(
                        "invalid height '{}'",
                        self.height_text.trim()
                    ))
                })?;
                (w, h)
            };

        RdpConfig::build(
            &self.host,
            default_port,
            self.username.clone(),
            self.password.clone(),
            Some(self.domain.clone()),
            width,
            height,
            self.color_depth,
            self.security,
            self.experience,
            self.resources.clone(),
            None,
        )
    }

    fn to_saved_session(&self, resolved_port: u16, width: u16, height: u16) -> SavedSession {
        SavedSession {
            host: self.host.trim().to_owned(),
            port: resolved_port,
            username: self.username.trim().to_owned(),
            domain: self.domain.trim().to_owned(),
            width,
            height,
            fit_monitor: self.preset == ResolutionPreset::FitMonitor || self.start_fullscreen,
            color_depth: self.color_depth,
            security: self.security,
            start_fullscreen: self.start_fullscreen,
            bandwidth: self.bandwidth,
            experience: self.experience,
            resources: self.resources.clone(),
        }
    }
}

struct ActiveSessionHandle {
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    update_rx: mpsc::UnboundedReceiver<FrameUpdate>,
    event_rx: mpsc::UnboundedReceiver<SessionEvent>,
    active_addr: String,
    desktop_width: u16,
    desktop_height: u16,
    dynamic_resize: bool,
}

/// Main `eframe` application hosting the tabbed Windows-RDP-style launcher
/// and low-latency remote desktop canvas using the local PC cursor.
pub struct RdpClientApp {
    tab: LauncherTab,
    form: ConnectionForm,
    status: ConnectionStatus,
    session: Option<ActiveSessionHandle>,
    texture: Option<TextureHandle>,
    clipboard_host: NativeClipboardHost,
    translator: InputTranslator,
    prev_modifiers: egui::Modifiers,
    last_pointer_sent: Option<(u16, u16)>,
    auto_connect: bool,
    theme_applied: bool,
    initial_focus_done: bool,
    is_fullscreen: bool,
    fullscreen_bar_pinned: bool,
    fullscreen_bar_visible: bool,
}

impl RdpClientApp {
    pub fn new(args: &CliArgs) -> Self {
        let auto_connect =
            args.host.is_some() && args.username.is_some() && args.password.is_some();
        let saved = storage::load_last_session();

        Self {
            tab: LauncherTab::General,
            form: ConnectionForm::from_cli_and_saved(args, saved),
            status: ConnectionStatus::Disconnected,
            session: None,
            texture: None,
            clipboard_host: NativeClipboardHost::new(),
            translator: InputTranslator::default(),
            prev_modifiers: egui::Modifiers::NONE,
            last_pointer_sent: None,
            auto_connect,
            theme_applied: false,
            initial_focus_done: false,
            is_fullscreen: false,
            fullscreen_bar_pinned: false,
            fullscreen_bar_visible: true,
        }
    }

    fn apply_graphite_theme(ctx: &egui::Context) {
        let mut style = (*ctx.style()).clone();
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
        style.spacing.interact_size = egui::vec2(40.0, 32.0);
        style.spacing.window_margin = Margin::same(16);

        let mut visuals = egui::Visuals::dark();
        visuals.override_text_color = Some(TEXT_PRIMARY);
        visuals.panel_fill = BG_WORKSPACE;
        visuals.window_fill = BG_CARD;
        visuals.extreme_bg_color = BG_RAISED;
        visuals.faint_bg_color = BG_CARD;

        visuals.widgets.noninteractive.bg_fill = BG_CARD;
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, HAIRLINE);
        visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_SECONDARY);
        visuals.widgets.noninteractive.corner_radius = CornerRadius::same(8);

        visuals.widgets.inactive.bg_fill = BG_RAISED;
        visuals.widgets.inactive.weak_bg_fill = BG_RAISED;
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, HAIRLINE);
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
        visuals.widgets.inactive.corner_radius = CornerRadius::same(8);

        visuals.widgets.hovered.bg_fill = BG_HOVER;
        visuals.widgets.hovered.weak_bg_fill = BG_HOVER;
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, HAIRLINE_STRONG);
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
        visuals.widgets.hovered.corner_radius = CornerRadius::same(8);

        visuals.widgets.active.bg_fill = BG_HOVER;
        visuals.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT_SELECT);
        visuals.widgets.active.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
        visuals.widgets.active.corner_radius = CornerRadius::same(8);

        visuals.selection.bg_fill = ACCENT_SELECT;
        visuals.selection.stroke = Stroke::new(1.0, TEXT_PRIMARY);

        style.visuals = visuals;
        ctx.set_style(style);
    }

    fn set_fullscreen(&mut self, ctx: &egui::Context, enabled: bool) {
        if self.is_fullscreen != enabled {
            self.is_fullscreen = enabled;
            self.fullscreen_bar_visible = enabled;
            ctx.send_viewport_cmd(ViewportCommand::Fullscreen(enabled));

            // If dynamic display resize is enabled during an active session, request monitor size
            if enabled {
                if let (Some(session), Some((mw, mh))) =
                    (&self.session, detect_physical_monitor_size(ctx))
                {
                    if session.dynamic_resize
                        && (session.desktop_width != mw || session.desktop_height != mh)
                    {
                        let _ = session.cmd_tx.send(SessionCommand::Resize {
                            width: u32::from(mw),
                            height: u32::from(mh),
                        });
                    }
                }
            }
        }
    }

    fn start_connection(&mut self, ctx: &egui::Context) {
        let monitor_px = detect_physical_monitor_size(ctx);
        let cfg = match self.form.to_config(monitor_px) {
            Ok(c) => c,
            Err(e) => {
                self.status = ConnectionStatus::Failed(e.to_string());
                return;
            }
        };

        // Persist last login details (excluding password)
        let saved_port = self.form.port_text.trim().parse::<u16>().unwrap_or(cfg.port);
        let saved = self.form.to_saved_session(saved_port, cfg.width, cfg.height);
        storage::save_last_session(&saved);

        let active_addr = cfg.socket_addr();
        let desktop_width = cfg.width;
        let desktop_height = cfg.height;
        let dynamic_resize = cfg.resources.dynamic_resize;

        let (update_tx, update_rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (clip_tx, clip_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();

        let clipboard_factory = if cfg.resources.clipboard {
            self.clipboard_host.attach_session(clip_tx)
        } else {
            self.clipboard_host.detach_session();
            None
        };

        let repaint_ctx = ctx.clone();
        let event_ctx = ctx.clone();

        self.status = ConnectionStatus::Connecting;
        self.texture = None;
        self.last_pointer_sent = None;
        self.session = Some(ActiveSessionHandle {
            cmd_tx,
            update_rx,
            event_rx,
            active_addr,
            desktop_width,
            desktop_height,
            dynamic_resize,
        });

        let spawn_res = std::thread::Builder::new()
            .name("rdp-session".to_owned())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = event_tx.send(SessionEvent::Disconnected(Some(e.to_string())));
                        event_ctx.request_repaint();
                        return;
                    }
                };

                let inner_event_tx = event_tx.clone();
                let inner_event_ctx = event_ctx.clone();
                let local = tokio::task::LocalSet::new();
                let result = local.block_on(&rt, async move {
                    let connected = connect_rdp(&cfg, clipboard_factory).await?;
                    let _ = inner_event_tx.send(SessionEvent::Connected);
                    inner_event_ctx.request_repaint();

                    let notify_redraw: Box<dyn Fn() + Send> = Box::new(move || {
                        repaint_ctx.request_repaint();
                    });
                    let sink = Box::new(ChannelFramebufferSink::new(
                        update_tx,
                        cfg.screenshot.clone(),
                        Some(notify_redraw),
                    ));
                    run_active_session(connected, cmd_rx, clip_rx, sink).await
                });

                match result {
                    Ok(()) => {
                        let _ = event_tx.send(SessionEvent::Disconnected(None));
                    }
                    Err(e) => {
                        error!(error = %e, "RDP session failed");
                        let _ = event_tx.send(SessionEvent::Disconnected(Some(e.to_string())));
                    }
                }
                event_ctx.request_repaint();
            });

        if let Err(e) = spawn_res {
            self.session = None;
            self.clipboard_host.detach_session();
            self.status = ConnectionStatus::Failed(format!("failed to spawn session thread: {e}"));
        }
    }

    fn disconnect(&mut self, ctx: &egui::Context) {
        if self.session.is_some() {
            info!("disconnecting active RDP session");
        }
        self.session = None;
        self.texture = None;
        self.clipboard_host.detach_session();
        self.status = ConnectionStatus::Disconnected;
        self.set_fullscreen(ctx, false);
    }

    fn poll_session_events(&mut self, ctx: &egui::Context) {
        let mut connected_now = false;
        let mut disconnect_reason: Option<Option<String>> = None;

        if let Some(session) = self.session.as_mut() {
            while let Ok(ev) = session.event_rx.try_recv() {
                match ev {
                    SessionEvent::Connected => {
                        self.status = ConnectionStatus::Connected;
                        connected_now = true;
                    }
                    SessionEvent::Disconnected(err) => {
                        disconnect_reason = Some(err);
                    }
                }
            }
        }

        if connected_now && self.form.start_fullscreen {
            self.set_fullscreen(ctx, true);
        }

        if let Some(maybe_err) = disconnect_reason {
            self.session = None;
            self.texture = None;
            self.clipboard_host.detach_session();
            self.set_fullscreen(ctx, false);
            self.status = match maybe_err {
                Some(err) => ConnectionStatus::Failed(err),
                None => ConnectionStatus::Disconnected,
            };
        }
    }

    fn render_launcher_rail(&mut self, ctx: &egui::Context, monitor_px: Option<(u16, u16)>) {
        egui::SidePanel::left("launcher_rail")
            .resizable(false)
            .exact_width(240.0)
            .frame(
                egui::Frame::new()
                    .fill(BG_RAIL)
                    .stroke(Stroke::new(1.0, HAIRLINE))
                    .inner_margin(Margin::same(20)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    draw_monitor_mark(ui, TEXT_PRIMARY);
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Rust RDP")
                            .size(16.0)
                            .color(TEXT_PRIMARY)
                            .strong(),
                    );
                });

                ui.add_space(16.0);

                let (dot_color, status_text) = match &self.status {
                    ConnectionStatus::Disconnected => (TEXT_MUTED, "Ready"),
                    ConnectionStatus::Connecting => (SEMANTIC_WARN, "Connecting"),
                    ConnectionStatus::Connected => (SEMANTIC_LIVE, "Connected"),
                    ConnectionStatus::Failed(_) => (SEMANTIC_ERR_TEXT, "Connection failed"),
                };
                ui.horizontal(|ui| {
                    draw_status_dot(ui, dot_color);
                    ui.label(RichText::new(status_text).size(13.0).color(TEXT_PRIMARY));
                });

                ui.add_space(20.0);
                draw_section_caption(ui, "Configuration");
                ui.add_space(8.0);

                for tab in [
                    LauncherTab::General,
                    LauncherTab::Display,
                    LauncherTab::LocalResources,
                    LauncherTab::Experience,
                ] {
                    let active = self.tab == tab;
                    let fill = if active { BG_RAISED } else { Color32::TRANSPARENT };
                    let stroke = if active {
                        Stroke::new(1.0, HAIRLINE_STRONG)
                    } else {
                        Stroke::NONE
                    };
                    let text_color = if active { TEXT_PRIMARY } else { TEXT_SECONDARY };
                    let btn = egui::Button::new(RichText::new(tab.label()).size(13.0).color(text_color))
                        .fill(fill)
                        .stroke(stroke)
                        .corner_radius(CornerRadius::same(8))
                        .min_size(egui::vec2(ui.available_width(), 34.0));
                    if ui.add(btn).clicked() {
                        self.tab = tab;
                    }
                    ui.add_space(2.0);
                }

                if let Some((mw, mh)) = monitor_px {
                    ui.add_space(20.0);
                    draw_section_caption(ui, "Display");
                    ui.add_space(8.0);
                    draw_meta_row(ui, "Monitor", &format!("{mw}×{mh}"));
                    draw_meta_row(ui, "Color", &format!("{}-bit", self.form.color_depth.bits()));
                }

                ui.add_space(20.0);
                draw_section_caption(ui, "Shortcuts");
                ui.add_space(8.0);
                draw_shortcut_row(ui, "F11", "Toggle full screen");
                draw_shortcut_row(ui, "Ctrl+Alt+F", "Toggle full screen");
                draw_shortcut_row(ui, "Enter", "Connect session");
            });
    }

    fn render_connection_workspace(&mut self, ctx: &egui::Context) {
        let monitor_px = detect_physical_monitor_size(ctx);
        self.form.sync_monitor_dimensions(monitor_px);

        self.render_launcher_rail(ctx, monitor_px);

        let is_connecting = self.status == ConnectionStatus::Connecting;
        let mut submit_requested = false;
        let should_focus_password = !self.initial_focus_done
            && self.tab == LauncherTab::General
            && !self.form.host.is_empty()
            && !self.form.username.is_empty()
            && self.form.password.is_empty();

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG_WORKSPACE).inner_margin(Margin::same(24)))
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.set_max_width(600.0);

                    let (heading, subtitle) = match self.tab {
                        LauncherTab::General => (
                            "Connection",
                            "Enter the target host, port, and sign-in credentials",
                        ),
                        LauncherTab::Display => (
                            "Display",
                            "Choose remote desktop resolution, color depth, and full-screen behavior",
                        ),
                        LauncherTab::LocalResources => (
                            "Local resources",
                            "Redirect clipboard, local folders, and audio into the remote session",
                        ),
                        LauncherTab::Experience => (
                            "Experience",
                            "Tune connection bandwidth and desktop visual effects for responsiveness",
                        ),
                    };

                    ui.label(RichText::new(heading).size(20.0).color(TEXT_PRIMARY));
                    ui.add_space(4.0);
                    ui.label(RichText::new(subtitle).size(13.0).color(TEXT_SECONDARY));
                    ui.add_space(20.0);

                    if let ConnectionStatus::Failed(ref err) = self.status {
                        egui::Frame::new()
                            .fill(SEMANTIC_ERR_BG)
                            .stroke(Stroke::new(1.0, SEMANTIC_ERR_BORDER))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::same(12))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(RichText::new(err).size(13.0).color(SEMANTIC_ERR_TEXT));
                            });
                        ui.add_space(16.0);
                    }

                    match self.tab {
                        LauncherTab::General => {
                            self.render_general_tab(
                                ui,
                                should_focus_password,
                                &mut submit_requested,
                            );
                        }
                        LauncherTab::Display => {
                            self.render_display_tab(ui, monitor_px);
                        }
                        LauncherTab::LocalResources => {
                            self.render_local_resources_tab(ui);
                        }
                        LauncherTab::Experience => {
                            self.render_experience_tab(ui);
                        }
                    }

                    ui.add_space(20.0);

                    ui.horizontal(|ui| {
                        let primary_label = if is_connecting {
                            "Connecting"
                        } else {
                            "Connect"
                        };
                        let primary_btn = egui::Button::new(
                            RichText::new(primary_label).size(14.0).color(BG_WORKSPACE),
                        )
                        .fill(TEXT_PRIMARY)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(8))
                        .min_size(egui::vec2(128.0, 36.0));

                        if ui.add_enabled(!is_connecting, primary_btn).clicked() {
                            submit_requested = true;
                        }

                        if is_connecting {
                            ui.add_space(8.0);
                            ui.spinner();
                            ui.add_space(4.0);
                            if ui
                                .add_sized([80.0, 36.0], egui::Button::new("Cancel"))
                                .clicked()
                            {
                                self.disconnect(ctx);
                            }
                        }
                    });
                });
            });

        if submit_requested && !is_connecting {
            self.start_connection(ctx);
        }
    }

    fn render_general_tab(
        &mut self,
        ui: &mut egui::Ui,
        should_focus_password: bool,
        submit_requested: &mut bool,
    ) {
        draw_group_card(ui, "Endpoint", |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new("Host or host:port")
                            .size(12.0)
                            .color(TEXT_SECONDARY),
                    );
                    ui.add_space(4.0);
                    let resp = ui.add_sized(
                        [360.0, 32.0],
                        egui::TextEdit::singleline(&mut self.form.host)
                            .hint_text("rdp.example.com or 192.0.2.10:3389")
                            .margin(egui::vec2(10.0, 6.0)),
                    );
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        *submit_requested = true;
                    }
                });

                ui.add_space(12.0);

                ui.vertical(|ui| {
                    ui.label(RichText::new("Port").size(12.0).color(TEXT_SECONDARY));
                    ui.add_space(4.0);
                    let resp = ui.add_sized(
                        [96.0, 32.0],
                        egui::TextEdit::singleline(&mut self.form.port_text)
                            .font(FontId::new(13.0, FontFamily::Monospace))
                            .hint_text("3389")
                            .margin(egui::vec2(10.0, 6.0)),
                    );
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        *submit_requested = true;
                    }
                });
            });
        });

        ui.add_space(12.0);

        draw_group_card(ui, "Credentials", |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new("Username").size(12.0).color(TEXT_SECONDARY));
                    ui.add_space(4.0);
                    let resp = ui.add_sized(
                        [228.0, 32.0],
                        egui::TextEdit::singleline(&mut self.form.username)
                            .hint_text("Administrator")
                            .margin(egui::vec2(10.0, 6.0)),
                    );
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        *submit_requested = true;
                    }
                });

                ui.add_space(12.0);

                ui.vertical(|ui| {
                    ui.label(RichText::new("Domain").size(12.0).color(TEXT_SECONDARY));
                    ui.add_space(4.0);
                    let resp = ui.add_sized(
                        [228.0, 32.0],
                        egui::TextEdit::singleline(&mut self.form.domain)
                            .hint_text("Optional")
                            .margin(egui::vec2(10.0, 6.0)),
                    );
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        *submit_requested = true;
                    }
                });
            });

            ui.add_space(12.0);

            ui.label(RichText::new("Password").size(12.0).color(TEXT_SECONDARY));
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let resp = ui.add_sized(
                    [396.0, 32.0],
                    egui::TextEdit::singleline(&mut self.form.password)
                        .password(!self.form.show_password)
                        .hint_text("Password")
                        .margin(egui::vec2(10.0, 6.0)),
                );
                if should_focus_password {
                    resp.request_focus();
                    self.initial_focus_done = true;
                }
                if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    *submit_requested = true;
                }

                let toggle_label = if self.form.show_password {
                    "Hide"
                } else {
                    "Show"
                };
                if ui
                    .add_sized([64.0, 32.0], egui::Button::new(toggle_label))
                    .clicked()
                {
                    self.form.show_password = !self.form.show_password;
                }
            });

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Security").size(12.0).color(TEXT_SECONDARY));
                ui.add_space(8.0);
                egui::ComboBox::from_id_salt("security_mode")
                    .width(200.0)
                    .selected_text(match self.form.security {
                        SecurityMode::Auto => "Automatic (NLA + TLS)",
                        SecurityMode::Nla => "Network Level Auth (NLA)",
                        SecurityMode::Tls => "TLS only",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.form.security,
                            SecurityMode::Auto,
                            "Automatic (NLA + TLS)",
                        );
                        ui.selectable_value(
                            &mut self.form.security,
                            SecurityMode::Nla,
                            "Network Level Auth (NLA)",
                        );
                        ui.selectable_value(
                            &mut self.form.security,
                            SecurityMode::Tls,
                            "TLS only",
                        );
                    });
            });
        });
    }

    fn render_display_tab(&mut self, ui: &mut egui::Ui, monitor_px: Option<(u16, u16)>) {
        draw_group_card(ui, "Resolution", |ui| {
            ui.horizontal(|ui| {
                for (preset, label) in [
                    (ResolutionPreset::Hd720, "1280×720"),
                    (ResolutionPreset::Hd900, "1600×900"),
                    (ResolutionPreset::Fhd1080, "1920×1080"),
                    (ResolutionPreset::FitMonitor, "Fit monitor"),
                ] {
                    let selected = self.form.preset == preset
                        || (self.form.start_fullscreen && preset == ResolutionPreset::FitMonitor);
                    let mut btn = egui::Button::new(
                        RichText::new(label).size(12.0).color(if selected {
                            TEXT_PRIMARY
                        } else {
                            TEXT_SECONDARY
                        }),
                    )
                    .corner_radius(CornerRadius::same(6));
                    if selected {
                        btn = btn
                            .fill(BG_HOVER)
                            .stroke(Stroke::new(1.0, ACCENT_SELECT));
                    }
                    if ui.add_sized([92.0, 28.0], btn).clicked() {
                        if preset != ResolutionPreset::FitMonitor {
                            self.form.start_fullscreen = false;
                        }
                        self.form.apply_preset(preset, monitor_px);
                    }
                }
            });

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                let locked = self.form.start_fullscreen;
                let w_resp = ui.add_enabled(
                    !locked,
                    egui::TextEdit::singleline(&mut self.form.width_text)
                        .desired_width(72.0)
                        .font(FontId::new(13.0, FontFamily::Monospace))
                        .margin(egui::vec2(8.0, 6.0)),
                );
                ui.label(RichText::new("×").size(13.0).color(TEXT_MUTED));
                let h_resp = ui.add_enabled(
                    !locked,
                    egui::TextEdit::singleline(&mut self.form.height_text)
                        .desired_width(72.0)
                        .font(FontId::new(13.0, FontFamily::Monospace))
                        .margin(egui::vec2(8.0, 6.0)),
                );
                if w_resp.changed() || h_resp.changed() {
                    self.form.preset = ResolutionPreset::Custom;
                }
            });

            ui.add_space(12.0);
            let fs_resp = ui.checkbox(
                &mut self.form.start_fullscreen,
                RichText::new("Start in full screen (fits current monitor)")
                    .size(13.0)
                    .color(TEXT_PRIMARY),
            );
            if fs_resp.changed() && self.form.start_fullscreen {
                self.form
                    .apply_preset(ResolutionPreset::FitMonitor, monitor_px);
            }

            ui.add_space(4.0);
            ui.checkbox(
                &mut self.form.resources.dynamic_resize,
                RichText::new("Dynamically resize remote desktop when switching full screen")
                    .size(13.0)
                    .color(TEXT_PRIMARY),
            );
        });

        ui.add_space(12.0);

        draw_group_card(ui, "Colors", |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Color depth").size(12.0).color(TEXT_SECONDARY));
                ui.add_space(8.0);
                egui::ComboBox::from_id_salt("color_depth")
                    .width(220.0)
                    .selected_text(self.form.color_depth.label())
                    .show_ui(ui, |ui| {
                        for depth in [
                            ColorDepth::TrueColor32,
                            ColorDepth::TrueColor24,
                            ColorDepth::HighColor16,
                        ] {
                            ui.selectable_value(&mut self.form.color_depth, depth, depth.label());
                        }
                    });
            });
            ui.add_space(4.0);
            ui.label(
                RichText::new("Lowering to 16-bit reduces bandwidth usage on slower connections")
                    .size(12.0)
                    .color(TEXT_MUTED),
            );
        });
    }

    fn render_local_resources_tab(&mut self, ui: &mut egui::Ui) {
        draw_group_card(ui, "Clipboard and drives", |ui| {
            ui.checkbox(
                &mut self.form.resources.clipboard,
                RichText::new("Clipboard redirection (copy and paste between PCs)")
                    .size(13.0)
                    .color(TEXT_PRIMARY),
            );

            ui.add_space(12.0);

            ui.checkbox(
                &mut self.form.resources.redirect_drive,
                RichText::new("Redirect a local folder as a remote drive")
                    .size(13.0)
                    .color(TEXT_PRIMARY),
            );

            if self.form.resources.redirect_drive {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(RichText::new("Share name").size(12.0).color(TEXT_SECONDARY));
                        ui.add_space(4.0);
                        ui.add_sized(
                            [140.0, 32.0],
                            egui::TextEdit::singleline(&mut self.form.resources.drive_name)
                                .hint_text("LocalShare")
                                .margin(egui::vec2(10.0, 6.0)),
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
                            [316.0, 32.0],
                            egui::TextEdit::singleline(&mut self.form.resources.drive_path)
                                .hint_text("C:\\Users\\Public\\Documents")
                                .margin(egui::vec2(10.0, 6.0)),
                        );
                    });
                });
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Appears inside the remote File Explorer under This PC")
                        .size(12.0)
                        .color(TEXT_MUTED),
                );
            }
        });

        ui.add_space(12.0);

        draw_group_card(ui, "Remote audio", |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Audio playback")
                        .size(12.0)
                        .color(TEXT_SECONDARY),
                );
                ui.add_space(8.0);
                egui::ComboBox::from_id_salt("audio_mode")
                    .width(220.0)
                    .selected_text(self.form.resources.audio_mode.label())
                    .show_ui(ui, |ui| {
                        for mode in [
                            AudioMode::PlayLocal,
                            AudioMode::PlayRemote,
                            AudioMode::DoNotPlay,
                        ] {
                            ui.selectable_value(
                                &mut self.form.resources.audio_mode,
                                mode,
                                mode.label(),
                            );
                        }
                    });
            });
        });
    }

    fn render_experience_tab(&mut self, ui: &mut egui::Ui) {
        draw_group_card(ui, "Connection speed", |ui| {
            let mut selected_bw = self.form.bandwidth;
            egui::ComboBox::from_id_salt("bandwidth_preset")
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
            if selected_bw != self.form.bandwidth {
                self.form.apply_bandwidth(selected_bw);
            }

            ui.add_space(16.0);
            ui.label(
                RichText::new("Allow the following desktop effects")
                    .size(12.0)
                    .color(TEXT_SECONDARY),
            );
            ui.add_space(8.0);

            let mut changed = false;
            changed |= ui
                .checkbox(
                    &mut self.form.experience.desktop_background,
                    "Desktop background",
                )
                .changed();
            changed |= ui
                .checkbox(
                    &mut self.form.experience.font_smoothing,
                    "Font smoothing",
                )
                .changed();
            changed |= ui
                .checkbox(
                    &mut self.form.experience.desktop_composition,
                    "Desktop composition",
                )
                .changed();
            changed |= ui
                .checkbox(
                    &mut self.form.experience.full_window_drag,
                    "Show window contents while dragging",
                )
                .changed();
            changed |= ui
                .checkbox(
                    &mut self.form.experience.menu_animations,
                    "Menu and window animation",
                )
                .changed();
            changed |= ui
                .checkbox(&mut self.form.experience.visual_styles, "Visual styles")
                .changed();

            if changed {
                self.form.bandwidth = BandwidthPreset::Custom;
            }
        });
    }

    fn render_remote_desktop(&mut self, ctx: &egui::Context) {
        let toggle_fs_shortcut = ctx.input(|i| {
            i.key_pressed(egui::Key::F11)
                || (i.modifiers.ctrl && i.modifiers.alt && i.key_pressed(egui::Key::F))
        });
        if toggle_fs_shortcut {
            self.set_fullscreen(ctx, !self.is_fullscreen);
        }

        let mut should_disconnect = false;
        let mut toggle_fullscreen = false;

        if !self.is_fullscreen {
            egui::TopBottomPanel::top("rdp_top_bar")
                .exact_height(36.0)
                .frame(
                    egui::Frame::new()
                        .fill(BG_RAIL)
                        .stroke(Stroke::new(1.0, HAIRLINE))
                        .inner_margin(Margin::symmetric(12, 4)),
                )
                .show(ctx, |ui| {
                    ui.horizontal_centered(|ui| {
                        draw_status_dot(ui, SEMANTIC_LIVE);
                        if let Some(ref session) = self.session {
                            ui.label(
                                RichText::new(&session.active_addr)
                                    .font(FontId::new(12.5, FontFamily::Monospace))
                                    .color(TEXT_PRIMARY),
                            );
                            ui.label(
                                RichText::new(format!(
                                    "{}×{}",
                                    session.desktop_width, session.desktop_height
                                ))
                                .font(FontId::new(12.0, FontFamily::Monospace))
                                .color(TEXT_MUTED),
                            );
                        }

                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("Disconnect")
                                                .size(12.0)
                                                .color(SEMANTIC_ERR_TEXT),
                                        )
                                        .fill(SEMANTIC_ERR_BG)
                                        .stroke(Stroke::new(1.0, SEMANTIC_ERR_BORDER))
                                        .corner_radius(CornerRadius::same(6)),
                                    )
                                    .clicked()
                                {
                                    should_disconnect = true;
                                }

                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("Full screen").size(12.0),
                                        )
                                        .corner_radius(CornerRadius::same(6)),
                                    )
                                    .clicked()
                                {
                                    toggle_fullscreen = true;
                                }
                            },
                        );
                    });
                });
        }

        // Apply all pending dirty-rect partial or full framebuffer updates directly to the GPU texture
        if let Some(session) = self.session.as_mut() {
            while let Ok(update) = session.update_rx.try_recv() {
                match update {
                    FrameUpdate::Full(frame) => {
                        session.desktop_width = frame.width;
                        session.desktop_height = frame.height;
                        let image = ColorImage::from_rgba_unmultiplied(
                            [usize::from(frame.width), usize::from(frame.height)],
                            &frame.rgba,
                        );
                        match self.texture.as_mut() {
                            Some(tex) => tex.set(image, TextureOptions::LINEAR),
                            None => {
                                self.texture = Some(ctx.load_texture(
                                    "rdp_framebuffer",
                                    image,
                                    TextureOptions::LINEAR,
                                ));
                            }
                        }
                    }
                    FrameUpdate::Partial {
                        x,
                        y,
                        width,
                        height,
                        rgba,
                    } => {
                        if let Some(tex) = self.texture.as_mut() {
                            let patch = ColorImage::from_rgba_unmultiplied([width, height], &rgba);
                            tex.set_partial([x, y], patch, TextureOptions::LINEAR);
                        }
                    }
                }
            }
        }

        let mut pointer_over_fullscreen_bar = false;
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

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(Color32::BLACK))
            .show(ctx, |ui| {
                let Some(tex) = self.texture.as_ref() else {
                    ui.centered_and_justified(|ui| {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new("Waiting for initial remote frame")
                                    .size(13.0)
                                    .color(TEXT_SECONDARY),
                            );
                        });
                    });
                    return;
                };

                let tex_size = tex.size_vec2();
                let avail = ui.available_size();
                let scale = (avail.x / tex_size.x).min(avail.y / tex_size.y).max(0.01);
                let draw_size = tex_size * scale;

                let (rect, response) = ui.allocate_exact_size(avail, Sense::click_and_drag());
                let image_rect = Rect::from_center_size(rect.center(), draw_size);

                ui.painter().image(
                    tex.id(),
                    image_rect,
                    Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );

                if response.clicked() || response.hovered() {
                    response.request_focus();
                }

                if self.is_fullscreen {
                    let (bar_hovered, bar_disconnect, bar_windowed) =
                        self.render_fullscreen_connection_bar(ctx);
                    pointer_over_fullscreen_bar = bar_hovered;
                    if bar_disconnect {
                        should_disconnect = true;
                    }
                    if bar_windowed {
                        toggle_fullscreen = true;
                    }
                }

                if !pointer_over_fullscreen_bar {
                    self.forward_input_events(
                        ctx,
                        image_rect,
                        tex_size,
                        response.has_focus(),
                        toggle_fs_shortcut,
                    );
                }
            });

        if toggle_fullscreen {
            self.set_fullscreen(ctx, !self.is_fullscreen);
        }
        if should_disconnect {
            self.disconnect(ctx);
        }
    }

    fn render_fullscreen_connection_bar(&mut self, ctx: &egui::Context) -> (bool, bool, bool) {
        let mut hovered = false;
        let mut clicked_disconnect = false;
        let mut clicked_windowed = false;

        let show_bar = self.fullscreen_bar_pinned || self.fullscreen_bar_visible;

        if !show_bar {
            egui::Area::new(egui::Id::new("rdp_fs_handle"))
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
                        Color32::from_rgba_unmultiplied(237, 237, 237, 64),
                    );
                    if resp.hovered() {
                        self.fullscreen_bar_visible = true;
                        hovered = true;
                    }
                });
            return (hovered, false, false);
        }

        let area_resp = egui::Area::new(egui::Id::new("rdp_fs_bar"))
            .anchor(Align2::CENTER_TOP, egui::vec2(0.0, 0.0))
            .order(Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(BG_CARD)
                    .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                    .corner_radius(CornerRadius {
                        nw: 0,
                        ne: 0,
                        sw: 10,
                        se: 10,
                    })
                    .shadow(Shadow {
                        offset: [0, 6],
                        blur: 16,
                        spread: 0,
                        color: Color32::from_black_alpha(120),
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
                            .corner_radius(CornerRadius::same(6));
                            if self.fullscreen_bar_pinned {
                                pin_btn = pin_btn
                                    .fill(BG_HOVER)
                                    .stroke(Stroke::new(1.0, ACCENT_SELECT));
                            }
                            if ui.add(pin_btn).clicked() {
                                self.fullscreen_bar_pinned = !self.fullscreen_bar_pinned;
                            }

                            ui.add_space(8.0);
                            draw_status_dot(ui, SEMANTIC_LIVE);

                            if let Some(ref session) = self.session {
                                ui.label(
                                    RichText::new(&session.active_addr)
                                        .font(FontId::new(12.0, FontFamily::Monospace))
                                        .color(TEXT_PRIMARY),
                                );
                            }

                            ui.add_space(12.0);

                            if ui
                                .add(
                                    egui::Button::new(RichText::new("Windowed").size(12.0))
                                        .corner_radius(CornerRadius::same(6)),
                                )
                                .clicked()
                            {
                                clicked_windowed = true;
                            }

                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("Disconnect")
                                            .size(12.0)
                                            .color(SEMANTIC_ERR_TEXT),
                                    )
                                    .fill(SEMANTIC_ERR_BG)
                                    .stroke(Stroke::new(1.0, SEMANTIC_ERR_BORDER))
                                    .corner_radius(CornerRadius::same(6)),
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

    fn forward_input_events(
        &mut self,
        ctx: &egui::Context,
        image_rect: Rect,
        tex_size: Vec2,
        has_focus: bool,
        skip_fullscreen_keys: bool,
    ) {
        let Some(session) = self.session.as_ref() else {
            return;
        };

        let mut pending = Vec::new();
        let mut coalesced_move: Option<(u16, u16)> = None;
        let events = ctx.input(|i| i.events.clone());
        let modifiers = ctx.input(|i| i.modifiers);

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
                    if has_focus {
                        pending.extend(self.translator.on_mouse_wheel(delta));
                    }
                }
                egui::Event::Key {
                    key,
                    pressed,
                    repeat,
                    ..
                } => {
                    if skip_fullscreen_keys && (key == egui::Key::F11 || key == egui::Key::F) {
                        continue;
                    }
                    if has_focus && !repeat {
                        pending.extend(self.translator.on_key(key, pressed));
                    }
                }
                _ => {}
            }
        }

        // Flush at most one coalesced mouse move per frame to keep TCP input latency near zero
        if let Some((rx, ry)) = coalesced_move {
            if self.last_pointer_sent != Some((rx, ry)) {
                self.last_pointer_sent = Some((rx, ry));
                pending.extend(self.translator.on_cursor_moved(rx, ry));
            }
        }

        if has_focus && modifiers != self.prev_modifiers {
            if modifiers.shift != self.prev_modifiers.shift {
                pending.extend(
                    self.translator
                        .on_modifier(Scancode::from_u8(false, 0x2A), modifiers.shift),
                );
            }
            if modifiers.ctrl != self.prev_modifiers.ctrl {
                pending.extend(
                    self.translator
                        .on_modifier(Scancode::from_u8(false, 0x1D), modifiers.ctrl),
                );
            }
            if modifiers.alt != self.prev_modifiers.alt {
                pending.extend(
                    self.translator
                        .on_modifier(Scancode::from_u8(false, 0x38), modifiers.alt),
                );
            }
            self.prev_modifiers = modifiers;
        }

        if !pending.is_empty() {
            let _ = session.cmd_tx.send(SessionCommand::Input(pending));
        }
    }
}

impl eframe::App for RdpClientApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !self.theme_applied {
            Self::apply_graphite_theme(ctx);
            self.theme_applied = true;
        }

        if self.auto_connect {
            self.auto_connect = false;
            self.start_connection(ctx);
        }

        self.poll_session_events(ctx);

        if self.status == ConnectionStatus::Connected {
            self.render_remote_desktop(ctx);
        } else {
            self.render_connection_workspace(ctx);
        }
    }
}

/// Computes the current monitor's physical pixel resolution (accounting for OS DPI scaling)
/// rounded to even dimensions as required by RDP servers.
fn detect_physical_monitor_size(ctx: &egui::Context) -> Option<(u16, u16)> {
    let ppp = ctx.pixels_per_point().max(1.0);
    let logical = ctx.input(|i| i.viewport().monitor_size)?;
    let raw_w = (logical.x * ppp).round() as u16;
    let raw_h = (logical.y * ppp).round() as u16;
    let w = (raw_w & !1).clamp(640, 7680);
    let h = (raw_h & !1).clamp(480, 4320);
    Some((w, h))
}

fn draw_group_card(ui: &mut egui::Ui, title: &str, add_contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).size(13.0).color(TEXT_PRIMARY));
            ui.add_space(12.0);
            add_contents(ui);
        });
}

fn draw_section_caption(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(12.0).color(TEXT_MUTED));
}

fn draw_meta_row(ui: &mut egui::Ui, key: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(key).size(12.0).color(TEXT_SECONDARY));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                RichText::new(value)
                    .font(FontId::new(12.0, FontFamily::Monospace))
                    .color(TEXT_PRIMARY),
            );
        });
    });
    ui.add_space(4.0);
}

fn draw_shortcut_row(ui: &mut egui::Ui, keycap: &str, action: &str) {
    ui.horizontal(|ui| {
        egui::Frame::new()
            .fill(BG_RAISED)
            .stroke(Stroke::new(1.0, HAIRLINE))
            .corner_radius(CornerRadius::same(4))
            .inner_margin(Margin::symmetric(6, 2))
            .show(ui, |ui| {
                ui.label(
                    RichText::new(keycap)
                        .font(FontId::new(11.0, FontFamily::Monospace))
                        .color(TEXT_PRIMARY),
                );
            });
        ui.label(RichText::new(action).size(12.0).color(TEXT_SECONDARY));
    });
    ui.add_space(4.0);
}

fn draw_status_dot(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.0, color);
}

fn draw_monitor_mark(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), Sense::hover());
    let stroke = Stroke::new(1.5, color);
    let screen = Rect::from_min_max(
        Pos2::new(rect.left() + 1.5, rect.top() + 2.5),
        Pos2::new(rect.right() - 1.5, rect.bottom() - 5.5),
    );
    ui.painter()
        .rect_stroke(screen, CornerRadius::same(2), stroke, egui::StrokeKind::Middle);
    let cx = rect.center().x;
    ui.painter().line_segment(
        [Pos2::new(cx, screen.bottom()), Pos2::new(cx, rect.bottom() - 2.0)],
        stroke,
    );
    ui.painter().line_segment(
        [
            Pos2::new(cx - 4.0, rect.bottom() - 2.0),
            Pos2::new(cx + 4.0, rect.bottom() - 2.0),
        ],
        stroke,
    );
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

/// Launches the interactive `eframe` GUI window.
pub fn run_gui(args: CliArgs) -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Rust RDP")
            .with_inner_size([920.0, 620.0])
            .with_min_inner_size([740.0, 520.0]),
        ..Default::default()
    };

    eframe::run_native(
        "Rust RDP",
        options,
        Box::new(move |_cc| Ok(Box::new(RdpClientApp::new(&args)))),
    )
    .map_err(|e| crate::error::RdpClientError::Window(e.to_string()))
}
