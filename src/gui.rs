use std::sync::Arc;

use eframe::egui::{self, Color32, ColorImage, CornerRadius, Margin, RichText, Stroke, TextureHandle, TextureOptions};
use ironrdp::input::Scancode;
use ironrdp::pdu::input::fast_path::FastPathInputEvent;
use tokio::sync::{mpsc, watch};
use tracing::{error, info};

use crate::config::{CliArgs, RdpConfig, SecurityMode};
use crate::connector::connect_rdp;
use crate::error::Result;
use crate::input::InputTranslator;
use crate::renderer::{FrameSnapshot, WatchFramebufferSink};
use crate::session::run_active_session;

/// Connection lifecycle state surfaced in the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ConnectionStatus {
    Disconnected,
    Connecting,
    Connected,
    Failed(String),
}

/// Messages sent from the background RDP session thread to the UI.
#[derive(Debug)]
enum SessionEvent {
    Connected,
    Disconnected(Option<String>),
}

/// Form state for the interactive connection launcher.
struct ConnectionForm {
    host: String,
    port_text: String,
    username: String,
    password: String,
    show_password: bool,
    domain: String,
    width_text: String,
    height_text: String,
    security: SecurityMode,
}

impl ConnectionForm {
    fn from_cli(args: &CliArgs) -> Self {
        Self {
            host: args.host.clone().unwrap_or_default(),
            port_text: args.port.to_string(),
            username: args.username.clone().unwrap_or_default(),
            password: args.password.clone().unwrap_or_default(),
            show_password: false,
            domain: args.domain.clone().unwrap_or_default(),
            width_text: args.width.to_string(),
            height_text: args.height.to_string(),
            security: args.security,
        }
    }

    fn to_config(&self) -> Result<RdpConfig> {
        let default_port: u16 = self.port_text.trim().parse().map_err(|_| {
            crate::error::RdpClientError::Config(format!(
                "invalid port '{}'",
                self.port_text.trim()
            ))
        })?;
        let width: u16 = self.width_text.trim().parse().map_err(|_| {
            crate::error::RdpClientError::Config(format!(
                "invalid width '{}'",
                self.width_text.trim()
            ))
        })?;
        let height: u16 = self.height_text.trim().parse().map_err(|_| {
            crate::error::RdpClientError::Config(format!(
                "invalid height '{}'",
                self.height_text.trim()
            ))
        })?;

        RdpConfig::build(
            &self.host,
            default_port,
            self.username.clone(),
            self.password.clone(),
            Some(self.domain.clone()),
            width,
            height,
            self.security,
            None,
        )
    }
}

struct ActiveSessionHandle {
    input_tx: mpsc::UnboundedSender<Vec<FastPathInputEvent>>,
    frame_rx: watch::Receiver<Option<Arc<FrameSnapshot>>>,
    event_rx: mpsc::UnboundedReceiver<SessionEvent>,
    active_addr: String,
}

/// Main `eframe` application hosting both the connection form and interactive remote desktop view.
pub struct RdpClientApp {
    form: ConnectionForm,
    status: ConnectionStatus,
    session: Option<ActiveSessionHandle>,
    texture: Option<TextureHandle>,
    translator: InputTranslator,
    prev_modifiers: egui::Modifiers,
    auto_connect: bool,
    theme_applied: bool,
}

impl RdpClientApp {
    pub fn new(args: &CliArgs) -> Self {
        let auto_connect =
            args.host.is_some() && args.username.is_some() && args.password.is_some();

        Self {
            form: ConnectionForm::from_cli(args),
            status: ConnectionStatus::Disconnected,
            session: None,
            texture: None,
            translator: InputTranslator::default(),
            prev_modifiers: egui::Modifiers::NONE,
            auto_connect,
            theme_applied: false,
        }
    }

    fn apply_operate_theme(ctx: &egui::Context) {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = Color32::from_rgb(17, 19, 21);
        visuals.window_fill = Color32::from_rgb(24, 27, 31);
        visuals.extreme_bg_color = Color32::from_rgb(14, 16, 18);
        visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(24, 27, 31);
        visuals.widgets.noninteractive.bg_stroke =
            Stroke::new(1.0, Color32::from_rgb(42, 47, 54));
        visuals.widgets.inactive.bg_fill = Color32::from_rgb(30, 34, 40);
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(48, 54, 62));
        visuals.widgets.hovered.bg_fill = Color32::from_rgb(38, 44, 52);
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(72, 82, 96));
        visuals.widgets.active.bg_fill = Color32::from_rgb(59, 130, 246);
        visuals.selection.bg_fill = Color32::from_rgb(59, 130, 246);
        ctx.set_visuals(visuals);
    }

    fn start_connection(&mut self, ctx: &egui::Context) {
        let cfg = match self.form.to_config() {
            Ok(c) => c,
            Err(e) => {
                self.status = ConnectionStatus::Failed(e.to_string());
                return;
            }
        };

        let active_addr = cfg.socket_addr();
        let (frame_tx, frame_rx) = watch::channel::<Option<Arc<FrameSnapshot>>>(None);
        let (input_tx, input_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();

        let repaint_ctx = ctx.clone();
        let event_ctx = ctx.clone();

        self.status = ConnectionStatus::Connecting;
        self.texture = None;
        self.session = Some(ActiveSessionHandle {
            input_tx,
            frame_rx,
            event_rx,
            active_addr,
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
                    let connected = connect_rdp(&cfg).await?;
                    let _ = inner_event_tx.send(SessionEvent::Connected);
                    inner_event_ctx.request_repaint();

                    let notify_redraw: Box<dyn Fn() + Send> = Box::new(move || {
                        repaint_ctx.request_repaint();
                    });
                    let sink = Box::new(WatchFramebufferSink::new(
                        frame_tx,
                        cfg.screenshot.clone(),
                        Some(notify_redraw),
                    ));
                    run_active_session(connected, input_rx, sink).await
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
            self.status = ConnectionStatus::Failed(format!("failed to spawn session thread: {e}"));
        }
    }

    fn disconnect(&mut self) {
        if self.session.is_some() {
            info!("disconnecting active RDP session");
        }
        self.session = None;
        self.texture = None;
        self.status = ConnectionStatus::Disconnected;
    }

    fn poll_session_events(&mut self) {
        let mut disconnect_reason: Option<Option<String>> = None;

        if let Some(session) = self.session.as_mut() {
            while let Ok(ev) = session.event_rx.try_recv() {
                match ev {
                    SessionEvent::Connected => {
                        self.status = ConnectionStatus::Connected;
                    }
                    SessionEvent::Disconnected(err) => {
                        disconnect_reason = Some(err);
                    }
                }
            }
        }

        if let Some(maybe_err) = disconnect_reason {
            self.session = None;
            self.texture = None;
            self.status = match maybe_err {
                Some(err) => ConnectionStatus::Failed(err),
                None => ConnectionStatus::Disconnected,
            };
        }
    }

    fn render_connection_screen(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(36.0);
                egui::Frame::new()
                    .fill(Color32::from_rgb(24, 27, 31))
                    .stroke(Stroke::new(1.0, Color32::from_rgb(42, 47, 54)))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::same(24))
                    .show(ui, |ui| {
                        ui.set_width(440.0);
                        ui.heading(
                            RichText::new("Rust RDP Client")
                                .size(20.0)
                                .color(Color32::from_rgb(240, 243, 247)),
                        );
                        ui.label(
                            RichText::new("Pure-Rust IronRDP + Rustls (no Windows mstsc libraries)")
                                .size(12.5)
                                .color(Color32::from_rgb(148, 156, 168)),
                        );
                        ui.add_space(16.0);

                        if let ConnectionStatus::Failed(ref err) = self.status {
                            egui::Frame::new()
                                .fill(Color32::from_rgb(56, 24, 28))
                                .stroke(Stroke::new(1.0, Color32::from_rgb(185, 64, 72)))
                                .corner_radius(CornerRadius::same(6))
                                .inner_margin(Margin::same(10))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.label(
                                        RichText::new(err)
                                            .size(12.5)
                                            .color(Color32::from_rgb(252, 198, 200)),
                                    );
                                });
                            ui.add_space(12.0);
                        }

                        egui::Grid::new("rdp_connect_grid")
                            .num_columns(2)
                            .spacing([12.0, 10.0])
                            .show(ui, |ui| {
                                ui.label("Host / host:port");
                                ui.add_sized(
                                    [280.0, 28.0],
                                    egui::TextEdit::singleline(&mut self.form.host)
                                        .hint_text("e.g. ww.workspace.abrha.online:20574"),
                                );
                                ui.end_row();

                                ui.label("Port (default)");
                                ui.add_sized(
                                    [120.0, 28.0],
                                    egui::TextEdit::singleline(&mut self.form.port_text)
                                        .hint_text("3389"),
                                );
                                ui.end_row();

                                ui.label("Username");
                                ui.add_sized(
                                    [280.0, 28.0],
                                    egui::TextEdit::singleline(&mut self.form.username)
                                        .hint_text("Administrator"),
                                );
                                ui.end_row();

                                ui.label("Password");
                                ui.horizontal(|ui| {
                                    ui.add_sized(
                                        [220.0, 28.0],
                                        egui::TextEdit::singleline(&mut self.form.password)
                                            .password(!self.form.show_password),
                                    );
                                    let toggle_label = if self.form.show_password {
                                        "Hide"
                                    } else {
                                        "Show"
                                    };
                                    if ui.button(toggle_label).clicked() {
                                        self.form.show_password = !self.form.show_password;
                                    }
                                });
                                ui.end_row();

                                ui.label("Domain (optional)");
                                ui.add_sized(
                                    [280.0, 28.0],
                                    egui::TextEdit::singleline(&mut self.form.domain)
                                        .hint_text("WORKGROUP or CORP"),
                                );
                                ui.end_row();

                                ui.label("Resolution");
                                ui.horizontal(|ui| {
                                    ui.add_sized(
                                        [72.0, 28.0],
                                        egui::TextEdit::singleline(&mut self.form.width_text),
                                    );
                                    ui.label("×");
                                    ui.add_sized(
                                        [72.0, 28.0],
                                        egui::TextEdit::singleline(&mut self.form.height_text),
                                    );
                                    if ui.button("720p").clicked() {
                                        self.form.width_text = "1280".to_owned();
                                        self.form.height_text = "720".to_owned();
                                    }
                                    if ui.button("1080p").clicked() {
                                        self.form.width_text = "1920".to_owned();
                                        self.form.height_text = "1080".to_owned();
                                    }
                                });
                                ui.end_row();

                                ui.label("Security");
                                egui::ComboBox::from_id_salt("security_mode")
                                    .selected_text(match self.form.security {
                                        SecurityMode::Auto => "Auto (NLA + TLS)",
                                        SecurityMode::Nla => "NLA (CredSSP)",
                                        SecurityMode::Tls => "TLS only",
                                    })
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(
                                            &mut self.form.security,
                                            SecurityMode::Auto,
                                            "Auto (NLA + TLS)",
                                        );
                                        ui.selectable_value(
                                            &mut self.form.security,
                                            SecurityMode::Nla,
                                            "NLA (CredSSP)",
                                        );
                                        ui.selectable_value(
                                            &mut self.form.security,
                                            SecurityMode::Tls,
                                            "TLS only",
                                        );
                                    });
                                ui.end_row();
                            });

                        ui.add_space(18.0);
                        let is_connecting = self.status == ConnectionStatus::Connecting;
                        ui.horizontal(|ui| {
                            let btn_text = if is_connecting {
                                "Connecting..."
                            } else {
                                "Connect"
                            };
                            let btn = egui::Button::new(
                                RichText::new(btn_text)
                                    .size(14.0)
                                    .color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(37, 99, 235))
                            .min_size(egui::vec2(130.0, 34.0));

                            if ui.add_enabled(!is_connecting, btn).clicked() {
                                self.start_connection(ctx);
                            }

                            if is_connecting {
                                ui.spinner();
                                if ui.button("Cancel").clicked() {
                                    self.disconnect();
                                }
                            }
                        });
                    });
            });
        });
    }

    fn render_remote_desktop(&mut self, ctx: &egui::Context) {
        let mut should_disconnect = false;

        egui::TopBottomPanel::top("rdp_top_bar")
            .exact_height(34.0)
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    if let Some(ref session) = self.session {
                        ui.label(
                            RichText::new(format!("Connected: {}", session.active_addr))
                                .size(12.5)
                                .color(Color32::from_rgb(203, 213, 225)),
                        );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Disconnect").clicked() {
                            should_disconnect = true;
                        }
                    });
                });
            });

        if should_disconnect {
            self.disconnect();
            return;
        }

        // Update texture if a new frame arrived
        let latest_frame = self
            .session
            .as_mut()
            .and_then(|s| s.frame_rx.borrow_and_update().clone());

        if let Some(frame) = latest_frame {
            let image = ColorImage::from_rgba_unmultiplied(
                [usize::from(frame.width), usize::from(frame.height)],
                &frame.rgba,
            );
            match self.texture.as_mut() {
                Some(tex) => tex.set(image, TextureOptions::LINEAR),
                None => {
                    self.texture =
                        Some(ctx.load_texture("rdp_framebuffer", image, TextureOptions::LINEAR));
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
                            ui.label("Waiting for initial remote desktop frame...");
                        });
                    });
                    return;
                };

                let tex_size = tex.size_vec2();
                let avail = ui.available_size();
                let scale = (avail.x / tex_size.x).min(avail.y / tex_size.y).max(0.01);
                let draw_size = tex_size * scale;

                let (rect, response) = ui.allocate_exact_size(avail, egui::Sense::click_and_drag());
                let image_rect = egui::Rect::from_center_size(rect.center(), draw_size);

                ui.painter().image(
                    tex.id(),
                    image_rect,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    Color32::WHITE,
                );

                if response.clicked() || response.hovered() {
                    response.request_focus();
                }

                self.forward_input_events(ctx, image_rect, tex_size, response.has_focus());
            });
    }

    fn forward_input_events(
        &mut self,
        ctx: &egui::Context,
        image_rect: egui::Rect,
        tex_size: egui::Vec2,
        has_focus: bool,
    ) {
        let Some(session) = self.session.as_ref() else {
            return;
        };

        let mut pending = Vec::new();
        let events = ctx.input(|i| i.events.clone());
        let modifiers = ctx.input(|i| i.modifiers);

        for ev in events {
            match ev {
                egui::Event::PointerMoved(pos) => {
                    if let Some((rx, ry)) = map_pointer(pos, image_rect, tex_size) {
                        pending.extend(self.translator.on_cursor_moved(rx, ry));
                    }
                }
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    ..
                } => {
                    if let Some((rx, ry)) = map_pointer(pos, image_rect, tex_size) {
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
                    if has_focus && !repeat {
                        pending.extend(self.translator.on_key(key, pressed));
                    }
                }
                _ => {}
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
            let _ = session.input_tx.send(pending);
        }
    }
}

impl eframe::App for RdpClientApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !self.theme_applied {
            Self::apply_operate_theme(ctx);
            self.theme_applied = true;
        }

        if self.auto_connect {
            self.auto_connect = false;
            self.start_connection(ctx);
        }

        self.poll_session_events();

        if self.status == ConnectionStatus::Connected {
            self.render_remote_desktop(ctx);
        } else {
            self.render_connection_screen(ctx);
        }
    }
}

fn map_pointer(
    pos: egui::Pos2,
    image_rect: egui::Rect,
    tex_size: egui::Vec2,
) -> Option<(u16, u16)> {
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
            .with_title("Rust RDP Client")
            .with_inner_size([1280.0, 780.0])
            .with_min_inner_size([640.0, 480.0]),
        ..Default::default()
    };

    eframe::run_native(
        "Rust RDP Client",
        options,
        Box::new(move |_cc| Ok(Box::new(RdpClientApp::new(&args)))),
    )
    .map_err(|e| crate::error::RdpClientError::Window(e.to_string()))
}
