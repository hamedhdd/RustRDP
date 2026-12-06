use eframe::egui::{
    self, Align2, Color32, ColorImage, CornerRadius, FontFamily, FontId, Margin, Order, Pos2, Rect,
    RichText, Sense, Shadow, Stroke, StrokeKind, TextureHandle, TextureOptions, Vec2,
    ViewportCommand,
};
use ironrdp::input::Scancode;
use tokio::sync::mpsc;
use tracing::{error, info};

use crate::artwork::{
    create_pc_card_texture, draw_dots_icon, draw_gear_icon, draw_grid_icon, draw_list_icon,
    draw_monitor_icon, draw_plus_icon, draw_search_icon, draw_star_icon,
};
use crate::clipboard::NativeClipboardHost;
use crate::config::{
    AudioMode, BandwidthPreset, CliArgs, ColorDepth, RdpConfig, SecurityMode,
};
use crate::connector::connect_rdp;
use crate::error::Result;
use crate::input::InputTranslator;
use crate::monitors::{
    combined_bounds, enumerate_monitors, resolve_selected_monitors, MonitorInfo, MonitorMode,
    VirtualDesktopBounds,
};
use crate::renderer::{ChannelFramebufferSink, FrameUpdate};
use crate::session::{run_active_session, SessionCommand};
use crate::storage::{self, PcProfile, ProfileStore};

// Graphite Dark Palette matching Windows App Gallery + Unslop Tokens
const BG_RAIL: Color32 = Color32::from_rgb(14, 14, 15); // #0E0E0F
const BG_WORKSPACE: Color32 = Color32::from_rgb(26, 26, 28); // #1A1A1C
const BG_CARD: Color32 = Color32::from_rgb(32, 33, 38); // #202126
const BG_CARD_FOOTER: Color32 = Color32::from_rgb(30, 32, 38);
const BG_CARD_FOOTER_HOVER: Color32 = Color32::from_rgb(38, 41, 49);
const BG_RAISED: Color32 = Color32::from_rgb(38, 39, 43); // #26272B
const BG_HOVER: Color32 = Color32::from_rgb(48, 50, 56); // #303238
const TEXT_PRIMARY: Color32 = Color32::from_rgb(240, 240, 242); // #F0F0F2
const TEXT_SECONDARY: Color32 = Color32::from_rgb(164, 166, 173); // #A4A6AD
const TEXT_MUTED: Color32 = Color32::from_rgb(128, 130, 138); // #80828A
const HAIRLINE: Color32 = Color32::from_rgba_premultiplied(240, 240, 242, 22);
const HAIRLINE_STRONG: Color32 = Color32::from_rgba_premultiplied(240, 240, 242, 46);
const ACCENT_BLUE: Color32 = Color32::from_rgb(76, 158, 255); // Windows App cobalt accent
const SEMANTIC_LIVE: Color32 = Color32::from_rgb(76, 195, 138);
const SEMANTIC_ERR_BG: Color32 = Color32::from_rgb(46, 22, 25);
const SEMANTIC_ERR_BORDER: Color32 = Color32::from_rgb(138, 48, 54);
const SEMANTIC_ERR_TEXT: Color32 = Color32::from_rgb(245, 188, 192);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavSection {
    Favorites,
    Devices,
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

/// Modal/overlay state for adding or editing a PC profile.
struct PcEditorState {
    is_new: bool,
    tab: EditorTab,
    profile: PcProfile,
    port_text: String,
    width_text: String,
    height_text: String,
    validation_error: Option<String>,
}

impl PcEditorState {
    fn new_pc() -> Self {
        let profile = PcProfile::new_default();
        Self::from_profile(profile, true)
    }

    fn edit_pc(profile: PcProfile) -> Self {
        Self::from_profile(profile, false)
    }

    fn from_profile(profile: PcProfile, is_new: bool) -> Self {
        let port_text = profile.port.to_string();
        let width_text = profile.width.to_string();
        let height_text = profile.height.to_string();
        Self {
            is_new,
            tab: EditorTab::General,
            profile,
            port_text,
            width_text,
            height_text,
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
    focused_once: bool,
}

struct ActiveSessionHandle {
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    update_rx: mpsc::UnboundedReceiver<FrameUpdate>,
    event_rx: mpsc::UnboundedReceiver<SessionEvent>,
    active_addr: String,
    desktop_width: u16,
    desktop_height: u16,
    dynamic_resize: bool,
    target_monitors: Vec<MonitorInfo>,
    target_bounds: Option<VirtualDesktopBounds>,
    start_fullscreen: bool,
}

/// Main `eframe` application featuring the Windows-App-inspired Devices gallery,
/// multi-PC profile library, multi-monitor support, and non-disruptive borderless fullscreen.
pub struct RdpClientApp {
    nav: NavSection,
    store: ProfileStore,
    monitors: Vec<MonitorInfo>,
    search_query: String,
    remote_pcs_expanded: bool,
    editor: Option<PcEditorState>,
    connect_prompt: Option<ConnectPrompt>,

    status: ConnectionStatus,
    session: Option<ActiveSessionHandle>,
    rdp_texture: Option<TextureHandle>,
    card_texture: Option<TextureHandle>,
    clipboard_host: NativeClipboardHost,
    translator: InputTranslator,
    prev_modifiers: egui::Modifiers,
    last_pointer_sent: Option<(u16, u16)>,

    theme_applied: bool,
    is_fullscreen: bool,
    saved_window_rect: Option<(Pos2, Vec2)>,
    fullscreen_bar_pinned: bool,
    fullscreen_bar_visible: bool,
    cli_auto_connect: Option<(PcProfile, String)>,
}

impl RdpClientApp {
    pub fn new(args: &CliArgs) -> Self {
        let mut store = storage::load_profiles();
        let monitors = enumerate_monitors();

        // If CLI passed host + username + password, prepare an immediate auto-connect profile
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
                if !store.profiles.iter().any(|p| p.host == pc.host && p.port == pc.port) {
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
            connect_prompt: None,
            status: ConnectionStatus::Disconnected,
            session: None,
            rdp_texture: None,
            card_texture: None,
            clipboard_host: NativeClipboardHost::new(),
            translator: InputTranslator::default(),
            prev_modifiers: egui::Modifiers::NONE,
            last_pointer_sent: None,
            theme_applied: false,
            is_fullscreen: false,
            saved_window_rect: None,
            fullscreen_bar_pinned: false,
            fullscreen_bar_visible: true,
            cli_auto_connect,
        }
    }

    fn apply_theme(ctx: &egui::Context) {
        let mut style = (*ctx.style()).clone();
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
        style.spacing.interact_size = egui::vec2(36.0, 32.0);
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
        visuals.widgets.noninteractive.corner_radius = CornerRadius::same(6);

        visuals.widgets.inactive.bg_fill = BG_RAISED;
        visuals.widgets.inactive.weak_bg_fill = BG_RAISED;
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, HAIRLINE);
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
        visuals.widgets.inactive.corner_radius = CornerRadius::same(6);

        visuals.widgets.hovered.bg_fill = BG_HOVER;
        visuals.widgets.hovered.weak_bg_fill = BG_HOVER;
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, HAIRLINE_STRONG);
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
        visuals.widgets.hovered.corner_radius = CornerRadius::same(6);

        visuals.widgets.active.bg_fill = BG_HOVER;
        visuals.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT_BLUE);
        visuals.widgets.active.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
        visuals.widgets.active.corner_radius = CornerRadius::same(6);

        visuals.selection.bg_fill = ACCENT_BLUE;
        visuals.selection.stroke = Stroke::new(1.0, TEXT_PRIMARY);

        style.visuals = visuals;
        ctx.set_style(style);
    }

    /// Enters or exits **Borderless Windowed Fullscreen** on the target monitor(s).
    /// Deliberately avoids `ViewportCommand::Fullscreen(true)` so Windows DWM does NOT
    /// trigger exclusive fullscreen mode switches that disturb other open Windows RDP (`mstsc`) windows.
    fn set_borderless_fullscreen(&mut self, ctx: &egui::Context, enabled: bool) {
        if self.is_fullscreen == enabled {
            return;
        }

        let ppp = ctx.pixels_per_point().max(1.0);

        if enabled {
            // Save current windowed outer position & inner size for clean restoration
            let prev = ctx.input(|i| {
                let outer = i.viewport().outer_rect.map(|r| r.min);
                let inner = i.viewport().inner_rect.map(|r| r.size());
                (outer, inner)
            });
            if let (Some(pos), Some(size)) = prev {
                self.saved_window_rect = Some((pos, size));
            }

            let bounds = self
                .session
                .as_ref()
                .and_then(|s| s.target_bounds)
                .or_else(|| combined_bounds(&self.monitors[..self.monitors.len().min(1)]));

            if let Some(b) = bounds {
                ctx.send_viewport_cmd(ViewportCommand::Decorations(false));
                ctx.send_viewport_cmd(ViewportCommand::OuterPosition(Pos2::new(
                    b.left as f32 / ppp,
                    b.top as f32 / ppp,
                )));
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(Vec2::new(
                    b.width as f32 / ppp,
                    b.height as f32 / ppp,
                )));

                // Push dynamic monitor layout / resize to server if session is active
                if let Some(ref session) = self.session {
                    if session.target_monitors.len() > 1 {
                        let _ = session
                            .cmd_tx
                            .send(SessionCommand::SetMonitorLayout(session.target_monitors.clone()));
                    } else if session.dynamic_resize
                        && (u32::from(session.desktop_width) != b.width
                            || u32::from(session.desktop_height) != b.height)
                    {
                        let _ = session.cmd_tx.send(SessionCommand::Resize {
                            width: b.width,
                            height: b.height,
                        });
                    }
                }
            }

            self.is_fullscreen = true;
            self.fullscreen_bar_visible = true;
        } else {
            ctx.send_viewport_cmd(ViewportCommand::Decorations(true));
            if let Some((pos, size)) = self.saved_window_rect.take() {
                ctx.send_viewport_cmd(ViewportCommand::OuterPosition(pos));
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(size));
            } else {
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(Vec2::new(1120.0, 680.0)));
            }
            self.is_fullscreen = false;
            self.fullscreen_bar_visible = false;
        }
    }

    fn connect_profile(&mut self, ctx: &egui::Context, mut profile: PcProfile, password: String) {
        // Refresh monitor list in case user plugged/unplugged a display
        self.monitors = enumerate_monitors();
        let target_monitors = resolve_selected_monitors(
            &self.monitors,
            &profile.monitor_mode,
            profile.selected_monitor_index,
        );
        let target_bounds = combined_bounds(&target_monitors);

        let (width, height) = if profile.start_fullscreen
            || profile.fit_monitor
            || target_monitors.len() > 1
        {
            if let Some(b) = target_bounds {
                (b.width.min(u32::from(u16::MAX)) as u16, b.height.min(u32::from(u16::MAX)) as u16)
            } else {
                (profile.width, profile.height)
            }
        } else {
            (profile.width, profile.height)
        };

        // Persist updated username if modified in the connect modal (never password!)
        if let Some(existing) = self.store.profiles.iter_mut().find(|p| p.id == profile.id) {
            existing.username = profile.username.clone();
            storage::save_profiles(&self.store);
        }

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
                self.status = ConnectionStatus::Failed(e.to_string());
                return;
            }
        };

        profile.width = cfg.width;
        profile.height = cfg.height;

        let active_addr = cfg.socket_addr();
        let desktop_width = cfg.width;
        let desktop_height = cfg.height;
        let dynamic_resize = cfg.resources.dynamic_resize;
        let start_fullscreen = profile.start_fullscreen || target_monitors.len() > 1;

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

        self.connect_prompt = None;
        self.editor = None;
        self.status = ConnectionStatus::Connecting;
        self.rdp_texture = None;
        self.last_pointer_sent = None;
        self.session = Some(ActiveSessionHandle {
            cmd_tx,
            update_rx,
            event_rx,
            active_addr,
            desktop_width,
            desktop_height,
            dynamic_resize,
            target_monitors,
            target_bounds,
            start_fullscreen,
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
        self.rdp_texture = None;
        self.clipboard_host.detach_session();
        self.status = ConnectionStatus::Disconnected;
        self.set_borderless_fullscreen(ctx, false);
    }

    fn poll_session_events(&mut self, ctx: &egui::Context) {
        let mut connected_now = false;
        let mut should_fs = false;
        let mut disconnect_reason: Option<Option<String>> = None;

        if let Some(session) = self.session.as_mut() {
            while let Ok(ev) = session.event_rx.try_recv() {
                match ev {
                    SessionEvent::Connected => {
                        self.status = ConnectionStatus::Connected;
                        connected_now = true;
                        should_fs = session.start_fullscreen;
                    }
                    SessionEvent::Disconnected(err) => {
                        disconnect_reason = Some(err);
                    }
                }
            }
        }

        if connected_now && should_fs {
            self.set_borderless_fullscreen(ctx, true);
        }

        if let Some(maybe_err) = disconnect_reason {
            self.session = None;
            self.rdp_texture = None;
            self.clipboard_host.detach_session();
            self.set_borderless_fullscreen(ctx, false);
            self.status = match maybe_err {
                Some(err) => ConnectionStatus::Failed(err),
                None => ConnectionStatus::Disconnected,
            };
        }
    }

    /// Slim Windows-App-style left icon rail (`Favorites`, `Devices`, `+ Add`, bottom `Settings`).
    fn render_icon_rail(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("windows_app_rail")
            .resizable(false)
            .exact_width(68.0)
            .frame(
                egui::Frame::new()
                    .fill(BG_RAIL)
                    .stroke(Stroke::new(1.0, HAIRLINE))
                    .inner_margin(Margin::symmetric(6, 12)),
            )
            .show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    // Favorites
                    if rail_nav_item(
                        ui,
                        "Favorites",
                        self.nav == NavSection::Favorites && self.editor.is_none(),
                        |p, r, active| {
                            draw_star_icon(
                                p,
                                r.center(),
                                8.0,
                                active,
                                if active { ACCENT_BLUE } else { TEXT_SECONDARY },
                            )
                        },
                    ) {
                        self.nav = NavSection::Favorites;
                        self.editor = None;
                    }

                    ui.add_space(4.0);

                    // Devices
                    if rail_nav_item(
                        ui,
                        "Devices",
                        self.nav == NavSection::Devices && self.editor.is_none(),
                        |p, r, active| {
                            draw_monitor_icon(
                                p,
                                r,
                                if active { ACCENT_BLUE } else { TEXT_SECONDARY },
                                active,
                            )
                        },
                    ) {
                        self.nav = NavSection::Devices;
                        self.editor = None;
                    }

                    ui.add_space(8.0);
                    let (sep_rect, _) = ui.allocate_exact_size(egui::vec2(36.0, 1.0), Sense::hover());
                    ui.painter().rect_filled(sep_rect, CornerRadius::ZERO, HAIRLINE_STRONG);
                    ui.add_space(8.0);

                    // + Add
                    let adding = self.editor.as_ref().is_some_and(|e| e.is_new);
                    if rail_nav_item(ui, "Add", adding, |p, r, active| {
                        draw_plus_icon(
                            p,
                            r,
                            if active { ACCENT_BLUE } else { TEXT_SECONDARY },
                        )
                    }) {
                        self.monitors = enumerate_monitors();
                        self.editor = Some(PcEditorState::new_pc());
                    }
                });

                // Bottom-pinned Settings icon
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
                    if rail_nav_item(
                        ui,
                        "Settings",
                        self.nav == NavSection::Settings && self.editor.is_none(),
                        |p, r, active| {
                            draw_gear_icon(
                                p,
                                r,
                                if active { ACCENT_BLUE } else { TEXT_SECONDARY },
                            )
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
            .frame(egui::Frame::new().fill(BG_WORKSPACE).inner_margin(Margin::same(28)))
            .show(ctx, |ui| {
                // Status / error banners
                if self.status == ConnectionStatus::Connecting {
                    egui::Frame::new()
                        .fill(BG_CARD)
                        .stroke(Stroke::new(1.0, ACCENT_BLUE))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(14, 10))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                let addr = self
                                    .session
                                    .as_ref()
                                    .map(|s| s.active_addr.as_str())
                                    .unwrap_or("");
                                ui.label(
                                    RichText::new(format!("Connecting to {addr}"))
                                        .size(13.0)
                                        .color(TEXT_PRIMARY),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.button("Cancel").clicked() {
                                            self.disconnect(ctx);
                                        }
                                    },
                                );
                            });
                        });
                    ui.add_space(16.0);
                } else if let ConnectionStatus::Failed(ref err) = self.status {
                    let mut dismiss = false;
                    egui::Frame::new()
                        .fill(SEMANTIC_ERR_BG)
                        .stroke(Stroke::new(1.0, SEMANTIC_ERR_BORDER))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(14, 10))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(err).size(13.0).color(SEMANTIC_ERR_TEXT));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.button("Dismiss").clicked() {
                                            dismiss = true;
                                        }
                                    },
                                );
                            });
                        });
                    if dismiss {
                        self.status = ConnectionStatus::Disconnected;
                    }
                    ui.add_space(16.0);
                }

                if self.editor.is_some() {
                    self.render_pc_editor(ui);
                } else {
                    match self.nav {
                        NavSection::Devices | NavSection::Favorites => {
                            self.render_devices_gallery(ui);
                        }
                        NavSection::Settings => {
                            self.render_settings_page(ui);
                        }
                    }
                }
            });

        self.render_connect_password_modal(ctx);
    }

    fn render_devices_gallery(&mut self, ui: &mut egui::Ui) {
        let is_favorites = self.nav == NavSection::Favorites;

        // Top header row: Title on left, Search box on right (matching Windows App screenshot)
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(if is_favorites { "Favorites" } else { "Devices" })
                    .size(26.0)
                    .strong()
                    .color(TEXT_PRIMARY),
            );

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                egui::Frame::new()
                    .fill(BG_RAISED)
                    .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::symmetric(10, 4))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let (icon_rect, _) =
                                ui.allocate_exact_size(egui::vec2(14.0, 14.0), Sense::hover());
                            draw_search_icon(ui.painter(), icon_rect, TEXT_MUTED);
                            ui.add(
                                egui::TextEdit::singleline(&mut self.search_query)
                                    .frame(false)
                                    .desired_width(210.0)
                                    .hint_text("Search"),
                            );
                        });
                    });
            });
        });

        ui.add_space(16.0);

        // Second toolbar row: A-Z sort | List / Grid toggle (right aligned)
        ui.horizontal(|ui| {
            let expand_label = if self.remote_pcs_expanded {
                "v  Remote PCs"
            } else {
                ">  Remote PCs"
            };
            if ui
                .add(
                    egui::Button::new(
                        RichText::new(expand_label)
                            .size(13.0)
                            .color(TEXT_PRIMARY),
                    )
                    .fill(Color32::TRANSPARENT)
                    .stroke(Stroke::NONE),
                )
                .clicked()
            {
                self.remote_pcs_expanded = !self.remote_pcs_expanded;
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // Grid view icon
                let (grid_rect, grid_resp) =
                    ui.allocate_exact_size(egui::vec2(28.0, 28.0), Sense::click());
                if grid_resp.hovered() {
                    ui.painter()
                        .rect_filled(grid_rect, CornerRadius::same(6), BG_HOVER);
                }
                draw_grid_icon(
                    ui.painter(),
                    grid_rect.shrink(6.0),
                    if self.store.grid_view {
                        ACCENT_BLUE
                    } else {
                        TEXT_SECONDARY
                    },
                );
                if grid_resp.clicked() && !self.store.grid_view {
                    self.store.grid_view = true;
                    storage::save_profiles(&self.store);
                }

                // List view icon
                let (list_rect, list_resp) =
                    ui.allocate_exact_size(egui::vec2(28.0, 28.0), Sense::click());
                if list_resp.hovered() {
                    ui.painter()
                        .rect_filled(list_rect, CornerRadius::same(6), BG_HOVER);
                }
                draw_list_icon(
                    ui.painter(),
                    list_rect.shrink(6.0),
                    if !self.store.grid_view {
                        ACCENT_BLUE
                    } else {
                        TEXT_SECONDARY
                    },
                );
                if list_resp.clicked() && self.store.grid_view {
                    self.store.grid_view = false;
                    storage::save_profiles(&self.store);
                }

                // Vertical divider
                let (div_rect, _) = ui.allocate_exact_size(egui::vec2(8.0, 16.0), Sense::hover());
                ui.painter().line_segment(
                    [
                        Pos2::new(div_rect.center().x, div_rect.top()),
                        Pos2::new(div_rect.center().x, div_rect.bottom()),
                    ],
                    Stroke::new(1.0, HAIRLINE_STRONG),
                );

                // Sort A-Z / Z-A
                let sort_label = if self.store.sort_asc { "A-Z v" } else { "Z-A ^" };
                if ui
                    .add(
                        egui::Button::new(RichText::new(sort_label).size(12.5).color(TEXT_SECONDARY))
                            .fill(Color32::TRANSPARENT)
                            .stroke(Stroke::NONE),
                    )
                    .clicked()
                {
                    self.store.sort_asc = !self.store.sort_asc;
                    storage::save_profiles(&self.store);
                }
            });
        });

        ui.add_space(12.0);

        if !self.remote_pcs_expanded {
            return;
        }

        // Filter & sort profiles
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

        visible.sort_by(|a, b| {
            let ord = a
                .display_title()
                .to_lowercase()
                .cmp(&b.display_title().to_lowercase());
            if self.store.sort_asc {
                ord
            } else {
                ord.reverse()
            }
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
                        RichText::new("Add a PC").size(13.5).color(BG_RAIL),
                    )
                    .fill(TEXT_PRIMARY)
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(8))
                    .min_size(egui::vec2(120.0, 36.0));
                    if ui.add(add_btn).clicked() {
                        self.monitors = enumerate_monitors();
                        self.editor = Some(PcEditorState::new_pc());
                    }
                }
            });
            return;
        }

        // Collect card actions so we don't mutate `self.store` mid-iteration
        enum CardAction {
            Connect(PcProfile),
            ToggleFavorite(String),
            Edit(PcProfile),
            Duplicate(PcProfile),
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
                            let (card_rect, card_resp) =
                                ui.allocate_exact_size(egui::vec2(card_w, card_h), Sense::click());

                            let hovered = card_resp.hovered();
                            let border_color = if hovered { HAIRLINE_STRONG } else { HAIRLINE };

                            // Card outer frame
                            ui.painter().rect_filled(
                                card_rect,
                                CornerRadius::same(10),
                                BG_CARD,
                            );

                            // Upper bloom artwork
                            let art_rect = Rect::from_min_size(
                                card_rect.min,
                                egui::vec2(card_w, art_h),
                            );
                            if let Some(ref tex) = self.card_texture {
                                ui.painter().image(
                                    tex.id(),
                                    art_rect,
                                    Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                                    Color32::WHITE,
                                );
                            }

                            // Multi-monitor pill badge on top-left of card when enabled
                            if matches!(
                                pc.monitor_mode,
                                MonitorMode::AllMonitors | MonitorMode::Selected(_)
                            ) {
                                let badge_rect = Rect::from_min_size(
                                    Pos2::new(art_rect.left() + 10.0, art_rect.top() + 10.0),
                                    egui::vec2(84.0, 22.0),
                                );
                                ui.painter().rect_filled(
                                    badge_rect,
                                    CornerRadius::same(4),
                                    Color32::from_rgba_unmultiplied(14, 18, 28, 200),
                                );
                                ui.painter().text(
                                    badge_rect.center(),
                                    Align2::CENTER_CENTER,
                                    "Multi-monitor",
                                    FontId::proportional(11.0),
                                    TEXT_PRIMARY,
                                );
                            }

                            // Top-right favorite star button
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

                            // Bottom dark footer bar
                            let footer_rect = Rect::from_min_size(
                                Pos2::new(card_rect.left(), art_rect.bottom()),
                                egui::vec2(card_w, footer_h),
                            );
                            ui.painter().rect_filled(
                                footer_rect,
                                CornerRadius {
                                    nw: 0,
                                    ne: 0,
                                    sw: 10,
                                    se: 10,
                                },
                                if hovered {
                                    BG_CARD_FOOTER_HOVER
                                } else {
                                    BG_CARD_FOOTER
                                },
                            );

                            // PC display title
                            ui.painter().text(
                                Pos2::new(footer_rect.left() + 14.0, footer_rect.center().y),
                                Align2::LEFT_CENTER,
                                pc.display_title(),
                                FontId::proportional(13.5),
                                TEXT_PRIMARY,
                            );

                            // Bottom-right `...` context menu button
                            let dots_rect = Rect::from_center_size(
                                Pos2::new(footer_rect.right() - 22.0, footer_rect.center().y),
                                egui::vec2(28.0, 28.0),
                            );
                            let dots_id = ui.id().with(("dots", &pc.id));
                            let dots_resp = ui.interact(dots_rect, dots_id, Sense::click());
                            if dots_resp.hovered() {
                                ui.painter().rect_filled(
                                    dots_rect,
                                    CornerRadius::same(6),
                                    BG_HOVER,
                                );
                            }
                            draw_dots_icon(ui.painter(), dots_rect, TEXT_SECONDARY);

                            let popup_id = ui.id().with(("menu", &pc.id));
                            if dots_resp.clicked() {
                                ui.memory_mut(|m| m.toggle_popup(popup_id));
                            }
                            egui::popup_below_widget(
                                ui,
                                popup_id,
                                &dots_resp,
                                egui::PopupCloseBehavior::CloseOnClick,
                                |ui| {
                                    ui.set_min_width(136.0);
                                    if ui.button("Connect").clicked() {
                                        action = Some(CardAction::Connect(pc.clone()));
                                    }
                                    if ui.button("Edit").clicked() {
                                        action = Some(CardAction::Edit(pc.clone()));
                                    }
                                    if ui.button("Duplicate").clicked() {
                                        action = Some(CardAction::Duplicate(pc.clone()));
                                    }
                                    let fav_lbl = if pc.favorite {
                                        "Remove favorite"
                                    } else {
                                        "Add to favorites"
                                    };
                                    if ui.button(fav_lbl).clicked() {
                                        action = Some(CardAction::ToggleFavorite(pc.id.clone()));
                                    }
                                    ui.separator();
                                    if ui
                                        .button(
                                            RichText::new("Delete").color(SEMANTIC_ERR_TEXT),
                                        )
                                        .clicked()
                                    {
                                        action = Some(CardAction::Delete(pc.id.clone()));
                                    }
                                },
                            );

                            // Outer hairline border drawn last
                            ui.painter().rect_stroke(
                                card_rect,
                                CornerRadius::same(10),
                                Stroke::new(1.0, border_color),
                                StrokeKind::Inside,
                            );

                            if card_resp.clicked() && !star_resp.clicked() && !dots_resp.clicked() {
                                action = Some(CardAction::Connect(pc.clone()));
                            }
                        }
                    });
                    ui.add_space(gap);
                }
            } else {
                // List view
                for pc in &visible {
                    egui::Frame::new()
                        .fill(BG_CARD)
                        .stroke(Stroke::new(1.0, HAIRLINE))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(14, 10))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let (icon_r, _) =
                                    ui.allocate_exact_size(egui::vec2(18.0, 18.0), Sense::hover());
                                draw_monitor_icon(ui.painter(), icon_r, ACCENT_BLUE, false);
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
                                            .button(RichText::new("Delete").color(SEMANTIC_ERR_TEXT))
                                            .clicked()
                                        {
                                            action = Some(CardAction::Delete(pc.id.clone()));
                                        }
                                        if ui.button("Edit").clicked() {
                                            action = Some(CardAction::Edit(pc.clone()));
                                        }
                                        if ui.button("Connect").clicked() {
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

        // Execute card action
        if let Some(act) = action {
            match act {
                CardAction::Connect(pc) => {
                    let username = pc.username.clone();
                    self.connect_prompt = Some(ConnectPrompt {
                        profile: pc,
                        username,
                        password: String::new(),
                        show_password: false,
                        focused_once: false,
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
                    if !pc.name.is_empty() {
                        pc.name = format!("{} (Copy)", pc.name);
                    }
                    self.store.profiles.push(pc);
                    storage::save_profiles(&self.store);
                }
                CardAction::Delete(id) => {
                    self.store.profiles.retain(|p| p.id != id);
                    storage::save_profiles(&self.store);
                }
            }
        }
    }

    fn render_pc_editor(&mut self, ui: &mut egui::Ui) {
        let monitors = self.monitors.clone();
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
                        .size(22.0)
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

            // Horizontal tab strip
            ui.horizontal(|ui| {
                for tab in [
                    EditorTab::General,
                    EditorTab::Display,
                    EditorTab::LocalResources,
                    EditorTab::Experience,
                ] {
                    let active = editor.tab == tab;
                    let mut btn = egui::Button::new(
                        RichText::new(tab.label()).size(13.0).color(if active {
                            TEXT_PRIMARY
                        } else {
                            TEXT_SECONDARY
                        }),
                    )
                    .corner_radius(CornerRadius::same(6));
                    if active {
                        btn = btn
                            .fill(BG_HOVER)
                            .stroke(Stroke::new(1.0, ACCENT_BLUE));
                    } else {
                        btn = btn.fill(BG_CARD);
                    }
                    if ui.add_sized([128.0, 32.0], btn).clicked() {
                        editor.tab = tab;
                    }
                }
            });

            ui.add_space(16.0);

            if let Some(ref err) = editor.validation_error {
                egui::Frame::new()
                    .fill(SEMANTIC_ERR_BG)
                    .stroke(Stroke::new(1.0, SEMANTIC_ERR_BORDER))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(RichText::new(err).size(13.0).color(SEMANTIC_ERR_TEXT));
                    });
                ui.add_space(12.0);
            }

            match editor.tab {
                EditorTab::General => {
                    draw_group_card(ui, "PC connection", |ui| {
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
                    });
                }
                EditorTab::Display => {
                    draw_group_card(ui, "Monitors", |ui| {
                        let selected_list = resolve_selected_monitors(
                            &monitors,
                            &editor.profile.monitor_mode,
                            editor.profile.selected_monitor_index,
                        );
                        draw_monitor_topology_preview(ui, &monitors, &selected_list);
                        ui.add_space(12.0);

                        ui.horizontal(|ui| {
                            let is_single = matches!(editor.profile.monitor_mode, MonitorMode::Single);
                            let is_all = matches!(editor.profile.monitor_mode, MonitorMode::AllMonitors);
                            let is_sel = matches!(editor.profile.monitor_mode, MonitorMode::Selected(_));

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

                    draw_group_card(ui, "Resolution and colors", |ui| {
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
                    draw_group_card(ui, "Clipboard, drives, and audio", |ui| {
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
                    });
                }
                EditorTab::Experience => {
                    draw_group_card(ui, "Connection speed and visual effects", |ui| {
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
                        if changed {
                            editor.profile.bandwidth = BandwidthPreset::Custom;
                        }
                    });
                }
            }

            ui.add_space(20.0);

            ui.horizontal(|ui| {
                let save_btn =
                    egui::Button::new(RichText::new("Save").size(13.5).color(BG_RAIL))
                        .fill(TEXT_PRIMARY)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(8))
                        .min_size(egui::vec2(104.0, 36.0));
                if ui.add(save_btn).clicked() {
                    if let Some(p) = editor.validate_and_finalize() {
                        save_only = Some(p);
                    }
                }

                let connect_btn = egui::Button::new(RichText::new("Save & Connect").size(13.5))
                    .corner_radius(CornerRadius::same(8))
                    .min_size(egui::vec2(132.0, 36.0));
                if ui.add(connect_btn).clicked() {
                    if let Some(p) = editor.validate_and_finalize() {
                        save_and_connect = Some(p);
                    }
                }

                if ui
                    .add_sized([88.0, 36.0], egui::Button::new("Cancel"))
                    .clicked()
                {
                    close_editor = true;
                }
            });
        });

        if let Some(p) = save_only.or_else(|| save_and_connect.clone()) {
            if let Some(existing) = self.store.profiles.iter_mut().find(|e| e.id == p.id) {
                *existing = p.clone();
            } else {
                self.store.profiles.push(p.clone());
            }
            storage::save_profiles(&self.store);
            self.editor = None;

            if let Some(pc) = save_and_connect {
                let username = pc.username.clone();
                self.connect_prompt = Some(ConnectPrompt {
                    profile: pc,
                    username,
                    password: String::new(),
                    show_password: false,
                    focused_once: false,
                });
            }
        } else if close_editor {
            self.editor = None;
        }
    }

    fn render_settings_page(&mut self, ui: &mut egui::Ui) {
        ui.set_max_width(680.0);
        ui.label(RichText::new("Settings").size(26.0).strong().color(TEXT_PRIMARY));
        ui.add_space(16.0);

        draw_group_card(ui, "Detected monitors", |ui| {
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

        draw_group_card(ui, "Keyboard shortcuts", |ui| {
            draw_shortcut_row(ui, "F11", "Toggle borderless full screen");
            draw_shortcut_row(ui, "Ctrl+Alt+F", "Toggle borderless full screen");
            draw_shortcut_row(ui, "Enter", "Connect from password prompt");
        });
    }

    fn render_connect_password_modal(&mut self, ctx: &egui::Context) {
        let mut do_connect: Option<(PcProfile, String)> = None;
        let mut cancel = false;

        if let Some(prompt) = self.connect_prompt.as_mut() {
            egui::Window::new(format!("Connect to {}", prompt.profile.display_title()))
                .collapsible(false)
                .resizable(false)
                .anchor(Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .fixed_size(egui::vec2(400.0, 210.0))
                .show(ctx, |ui| {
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

                    ui.add_space(16.0);
                    ui.horizontal(|ui| {
                        let btn = egui::Button::new(
                            RichText::new("Connect").size(13.5).color(BG_RAIL),
                        )
                        .fill(TEXT_PRIMARY)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(8))
                        .min_size(egui::vec2(112.0, 34.0));
                        if ui.add(btn).clicked() || enter_pressed {
                            let mut p = prompt.profile.clone();
                            p.username = prompt.username.trim().to_owned();
                            do_connect = Some((p, prompt.password.clone()));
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

        if let Some((profile, password)) = do_connect {
            self.connect_profile(ctx, profile, password);
        } else if cancel {
            self.connect_prompt = None;
        }
    }

    fn render_remote_desktop(&mut self, ctx: &egui::Context) {
        let toggle_fs_shortcut = ctx.input(|i| {
            i.key_pressed(egui::Key::F11)
                || (i.modifiers.ctrl && i.modifiers.alt && i.key_pressed(egui::Key::F))
        });
        if toggle_fs_shortcut {
            self.set_borderless_fullscreen(ctx, !self.is_fullscreen);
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
                        match self.rdp_texture.as_mut() {
                            Some(tex) => tex.set(image, TextureOptions::LINEAR),
                            None => {
                                self.rdp_texture = Some(ctx.load_texture(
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
                        if let Some(tex) = self.rdp_texture.as_mut() {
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
                let Some(tex) = self.rdp_texture.as_ref() else {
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
            self.set_borderless_fullscreen(ctx, !self.is_fullscreen);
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
                        Color32::from_rgba_unmultiplied(240, 240, 242, 64),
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
                                    .stroke(Stroke::new(1.0, ACCENT_BLUE));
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
                                if session.target_monitors.len() > 1 {
                                    ui.label(
                                        RichText::new(format!(
                                            "{} monitors",
                                            session.target_monitors.len()
                                        ))
                                        .size(11.5)
                                        .color(TEXT_MUTED),
                                    );
                                }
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
            Self::apply_theme(ctx);
            self.theme_applied = true;
        }

        if let Some((profile, password)) = self.cli_auto_connect.take() {
            self.connect_profile(ctx, profile, password);
        }

        self.poll_session_events(ctx);

        if self.status == ConnectionStatus::Connected {
            self.render_remote_desktop(ctx);
        } else {
            self.render_gallery_shell(ctx);
        }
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
            .rect_filled(rect, CornerRadius::same(6), BG_RAISED);
        // Active cobalt indicator pill on the left edge (matches Windows App rail)
        let pill = Rect::from_min_size(
            Pos2::new(rect.left() + 1.0, rect.top() + 12.0),
            egui::vec2(3.0, rect.height() - 24.0),
        );
        ui.painter()
            .rect_filled(pill, CornerRadius::same(2), ACCENT_BLUE);
    } else if resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(6), BG_CARD);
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

/// Draws a scaled visual diagram of all detected physical monitors, highlighting selected ones.
fn draw_monitor_topology_preview(
    ui: &mut egui::Ui,
    all: &[MonitorInfo],
    selected: &[MonitorInfo],
) {
    let (canvas, _) = ui.allocate_exact_size(egui::vec2(480.0, 96.0), Sense::hover());
    ui.painter()
        .rect_filled(canvas, CornerRadius::same(8), BG_RAIL);
    ui.painter().rect_stroke(
        canvas,
        CornerRadius::same(8),
        Stroke::new(1.0, HAIRLINE),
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
            Color32::from_rgba_unmultiplied(76, 158, 255, 56)
        } else {
            BG_RAISED
        };
        let stroke = if is_selected {
            Stroke::new(1.5, ACCENT_BLUE)
        } else {
            Stroke::new(1.0, HAIRLINE_STRONG)
        };
        ui.painter().rect_filled(r, CornerRadius::same(4), fill);
        ui.painter()
            .rect_stroke(r, CornerRadius::same(4), stroke, StrokeKind::Inside);
        ui.painter().text(
            r.center(),
            Align2::CENTER_CENTER,
            format!("{}", m.index + 1),
            FontId::new(13.0, FontFamily::Monospace),
            if is_selected { TEXT_PRIMARY } else { TEXT_MUTED },
        );
    }
}

fn draw_group_card(ui: &mut egui::Ui, title: &str, add_contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).size(13.5).color(TEXT_PRIMARY));
            ui.add_space(12.0);
            add_contents(ui);
        });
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
                        .font(FontId::new(11.5, FontFamily::Monospace))
                        .color(TEXT_PRIMARY),
                );
            });
        ui.label(RichText::new(action).size(12.5).color(TEXT_SECONDARY));
    });
    ui.add_space(4.0);
}

fn draw_status_dot(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.0, color);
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
            .with_inner_size([1120.0, 680.0])
            .with_min_inner_size([780.0, 520.0]),
        ..Default::default()
    };

    eframe::run_native(
        "Rust RDP",
        options,
        Box::new(move |_cc| Ok(Box::new(RdpClientApp::new(&args)))),
    )
    .map_err(|e| crate::error::RdpClientError::Window(e.to_string()))
}
