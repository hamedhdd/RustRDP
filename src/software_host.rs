use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, ViewportBuilder, ViewportCommand, ViewportId};
use egui_software_backend::{BufferMutRef, ColorFieldOrder, EguiSoftwareRender};
use softbuffer::Rect as SoftRect;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize};
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, OwnedDisplayHandle};
use winit::window::{Window, WindowId};

use crate::config::CliArgs;
use crate::error::{RdpClientError, Result};
use crate::graphics::RuntimeGraphicsInfo;
use crate::gui::RdpClientApp;
use crate::renderer::SharedFramebuffer;

/// Describes an active RDP framebuffer canvas that the CPU GDI host should blit
/// directly into the Win32 `softbuffer` DIB, completely bypassing `egui` software
/// triangle rasterization and texture re-uploads.
#[derive(Clone)]
pub struct DirectBlitTarget {
    pub framebuffer: Arc<SharedFramebuffer>,
    /// Destination rectangle in `egui` logical points.
    pub image_rect_pts: egui::Rect,
    /// `true` when the active session owns the full OS window in borderless fullscreen.
    pub is_fullscreen: bool,
    /// Bounding rect in `egui` logical points of any floating overlay (top connection bar,
    /// hover tooltips, connection-quality popover) to composite on top of the direct blit.
    pub overlay_rect_pts: Option<egui::Rect>,
}

enum SoftwareEvent {
    Repaint { when: Instant },
}

struct SoftwareHostApp {
    args: CliArgs,
    graphics_info: RuntimeGraphicsInfo,
    viewport_builder: ViewportBuilder,
    egui_ctx: egui::Context,
    softbuffer_ctx: softbuffer::Context<OwnedDisplayHandle>,
    renderer: EguiSoftwareRender,

    window: Option<Rc<Window>>,
    surface: Option<softbuffer::Surface<OwnedDisplayHandle, Rc<Window>>>,
    egui_winit: Option<egui_winit::State>,
    app: Option<RdpClientApp>,

    last_surface_size: (u32, u32),
    last_direct_rect: Option<[usize; 4]>,
    last_direct_fullscreen: bool,
    last_overlay_px: Option<[usize; 4]>,
    force_full_blit: bool,
    next_repaint_at: Option<Instant>,
    fatal_error: Option<String>,
}

impl SoftwareHostApp {
    fn new(
        args: CliArgs,
        graphics_info: RuntimeGraphicsInfo,
        viewport_builder: ViewportBuilder,
        egui_ctx: egui::Context,
        softbuffer_ctx: softbuffer::Context<OwnedDisplayHandle>,
    ) -> Self {
        let renderer = EguiSoftwareRender::new(ColorFieldOrder::Bgra)
            .with_allow_raster_opt(true)
            .with_convert_tris_to_rects(true)
            .with_caching(true);

        Self {
            args,
            graphics_info,
            viewport_builder,
            egui_ctx,
            softbuffer_ctx,
            renderer,
            window: None,
            surface: None,
            egui_winit: None,
            app: None,
            last_surface_size: (0, 0),
            last_direct_rect: None,
            last_direct_fullscreen: false,
            last_overlay_px: None,
            force_full_blit: true,
            next_repaint_at: None,
            fatal_error: None,
        }
    }

    fn apply_viewport_commands(
        window: &Window,
        commands: &[ViewportCommand],
        el: &ActiveEventLoop,
    ) -> bool {
        let mut geometry_changed = false;
        for cmd in commands {
            match cmd {
                ViewportCommand::Close => {
                    el.exit();
                }
                ViewportCommand::Title(title) => {
                    window.set_title(title);
                }
                ViewportCommand::Decorations(dec) => {
                    window.set_decorations(*dec);
                    geometry_changed = true;
                }
                ViewportCommand::OuterPosition(pos) => {
                    window.set_outer_position(LogicalPosition::new(pos.x, pos.y));
                    geometry_changed = true;
                }
                ViewportCommand::InnerSize(size) => {
                    let _ = window.request_inner_size(LogicalSize::new(size.x, size.y));
                    geometry_changed = true;
                }
                ViewportCommand::MinInnerSize(size) => {
                    window.set_min_inner_size(Some(LogicalSize::new(size.x, size.y)));
                }
                ViewportCommand::Minimized(min) => {
                    window.set_minimized(*min);
                }
                ViewportCommand::Maximized(max) => {
                    window.set_maximized(*max);
                    geometry_changed = true;
                }
                ViewportCommand::Focus => {
                    window.focus_window();
                }
                ViewportCommand::CursorVisible(vis) => {
                    window.set_cursor_visible(*vis);
                }
                ViewportCommand::Visible(vis) => {
                    window.set_visible(*vis);
                }
                _ => {}
            }
        }
        geometry_changed
    }

    fn render_redraw(&mut self, el: &ActiveEventLoop) {
        let (Some(window), Some(surface), Some(egui_winit), Some(app)) = (
            self.window.as_ref(),
            self.surface.as_mut(),
            self.egui_winit.as_mut(),
            self.app.as_mut(),
        ) else {
            return;
        };

        let size = window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        let w = size.width as usize;
        let h = size.height as usize;

        if self.last_surface_size != (size.width, size.height) {
            let Some(nw) = NonZeroU32::new(size.width) else {
                return;
            };
            let Some(nh) = NonZeroU32::new(size.height) else {
                return;
            };
            if let Err(err) = surface.resize(nw, nh) {
                self.fatal_error = Some(format!("softbuffer resize failed: {err}"));
                el.exit();
                return;
            }
            self.last_surface_size = (size.width, size.height);
            self.force_full_blit = true;
        }

        let raw_input = egui_winit.take_egui_input(window);
        let full_output = self.egui_ctx.run(raw_input, |ctx| {
            app.render_frame(ctx);
        });

        egui_winit.handle_platform_output(window, full_output.platform_output);

        if let Some(vp_out) = full_output.viewport_output.get(&ViewportId::ROOT) {
            if Self::apply_viewport_commands(window, &vp_out.commands, el) {
                self.force_full_blit = true;
            }
            let delay = vp_out.repaint_delay;
            if delay.is_zero() {
                self.next_repaint_at = Some(Instant::now());
                window.request_redraw();
            } else if delay < Duration::from_secs(3600) {
                self.next_repaint_at = Some(Instant::now() + delay);
            } else {
                self.next_repaint_at = None;
            }
        }

        let ppp = full_output.pixels_per_point.max(0.5);
        let direct_blit = app.take_direct_blit_target();

        let mut buffer = match surface.buffer_mut() {
            Ok(b) => b,
            Err(err) => {
                self.fatal_error = Some(format!("softbuffer buffer_mut failed: {err}"));
                el.exit();
                return;
            }
        };

        if let Some(blit) = direct_blit {
            let target = rect_pts_to_px(blit.image_rect_pts, ppp, w, h);
            let overlay_px = blit
                .overlay_rect_pts
                .map(|r| rect_pts_to_px(r, ppp, w, h))
                .filter(|r| r[2] > 0 && r[3] > 0);
            let layout_changed = self.force_full_blit
                || self.last_direct_rect != Some(target)
                || self.last_direct_fullscreen != blit.is_fullscreen;

            if blit.is_fullscreen {
                // FASTEST PATH: Borderless fullscreen direct Win32 GDI BitBlt!
                // Skips egui software mesh rasterization of the 2M-pixel desktop completely.
                if layout_changed {
                    buffer.fill(0x0000_0000);
                }

                let fb_damage = blit.framebuffer.blit_to_xrgb(
                    &mut buffer,
                    w,
                    h,
                    target,
                    layout_changed,
                );

                // Union previous + current overlay bounds so hiding, moving tooltips, or
                // closing the Connection Info popover cleanly restores desktop pixels behind it
                // with zero shadow buildup and zero full-screen re-blit.
                let overlay_damage = union_px_rects(self.last_overlay_px, overlay_px);
                if let Some(restore_rect) = overlay_damage {
                    if !layout_changed {
                        blit.framebuffer
                            .restore_dst_region_xrgb(&mut buffer, w, h, target, restore_rect);
                    }
                }

                if overlay_px.is_some() {
                    let primitives = self
                        .egui_ctx
                        .tessellate(full_output.shapes, full_output.pixels_per_point);
                    if !primitives.is_empty() {
                        let byte_buf: &mut [[u8; 4]] = bytemuck::cast_slice_mut(&mut buffer);
                        let mut buf_ref = BufferMutRef::new(byte_buf, w, h);
                        self.renderer.render(
                            &mut buf_ref,
                            &primitives,
                            &full_output.textures_delta,
                            full_output.pixels_per_point,
                        );
                    }
                }

                self.last_direct_rect = Some(target);
                self.last_direct_fullscreen = true;
                self.last_overlay_px = overlay_px;
                self.force_full_blit = false;

                let mut damages: Vec<SoftRect> = Vec::with_capacity(2);
                if layout_changed {
                    if let (Some(nw), Some(nh)) =
                        (NonZeroU32::new(w as u32), NonZeroU32::new(h as u32))
                    {
                        damages.push(SoftRect {
                            x: 0,
                            y: 0,
                            width: nw,
                            height: nh,
                        });
                    }
                } else {
                    if let Some([dx, dy, dw, dh]) = fb_damage {
                        if let (Some(nw), Some(nh)) =
                            (NonZeroU32::new(dw as u32), NonZeroU32::new(dh as u32))
                        {
                            damages.push(SoftRect {
                                x: dx as u32,
                                y: dy as u32,
                                width: nw,
                                height: nh,
                            });
                        }
                    }
                    if let Some([ox, oy, ow, oh]) = overlay_damage {
                        if let (Some(nw), Some(nh)) =
                            (NonZeroU32::new(ow as u32), NonZeroU32::new(oh as u32))
                        {
                            damages.push(SoftRect {
                                x: ox as u32,
                                y: oy as u32,
                                width: nw,
                                height: nh,
                            });
                        }
                    }
                }

                if !damages.is_empty() {
                    let _ = buffer.present_with_damage(&damages);
                }
                return;
            } else {
                // Windowed embedded session: tile-cached egui renders gallery + toolbar chrome,
                // then direct zero-copy blit paints the RDP desktop straight into `target`!
                let primitives = self
                    .egui_ctx
                    .tessellate(full_output.shapes, full_output.pixels_per_point);
                {
                    let byte_buf: &mut [[u8; 4]] = bytemuck::cast_slice_mut(&mut buffer);
                    let mut buf_ref = BufferMutRef::new(byte_buf, w, h);
                    self.renderer.render(
                        &mut buf_ref,
                        &primitives,
                        &full_output.textures_delta,
                        full_output.pixels_per_point,
                    );
                }
                let _ = blit
                    .framebuffer
                    .blit_to_xrgb(&mut buffer, w, h, target, true);

                self.last_direct_rect = Some(target);
                self.last_direct_fullscreen = false;
                self.last_overlay_px = None;
                self.force_full_blit = false;

                let _ = buffer.present();
                return;
            }
        }

        // Standard UI path (Devices gallery, settings, password modal, cert prompt)
        self.last_direct_rect = None;
        self.last_direct_fullscreen = false;
        self.last_overlay_px = None;
        self.force_full_blit = false;

        let primitives = self
            .egui_ctx
            .tessellate(full_output.shapes, full_output.pixels_per_point);
        {
            let byte_buf: &mut [[u8; 4]] = bytemuck::cast_slice_mut(&mut buffer);
            let mut buf_ref = BufferMutRef::new(byte_buf, w, h);
            self.renderer.render(
                &mut buf_ref,
                &primitives,
                &full_output.textures_delta,
                full_output.pixels_per_point,
            );
        }
        let _ = buffer.present();
    }
}

impl ApplicationHandler<SoftwareEvent> for SoftwareHostApp {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let window = match egui_winit::create_window(&self.egui_ctx, el, &self.viewport_builder) {
            Ok(w) => Rc::new(w),
            Err(err) => {
                self.fatal_error = Some(format!("failed to create window: {err}"));
                el.exit();
                return;
            }
        };
        let surface = match softbuffer::Surface::new(&self.softbuffer_ctx, Rc::clone(&window)) {
            Ok(s) => s,
            Err(err) => {
                self.fatal_error = Some(format!("failed to create GDI surface: {err}"));
                el.exit();
                return;
            }
        };
        let egui_winit = egui_winit::State::new(
            self.egui_ctx.clone(),
            ViewportId::ROOT,
            window.as_ref(),
            Some(window.scale_factor() as f32),
            None,
            None,
        );
        let mut app = RdpClientApp::new(&self.args, self.graphics_info.clone());
        app.set_direct_blit_mode(true);

        window.request_redraw();
        self.window = Some(window);
        self.surface = Some(surface);
        self.egui_winit = Some(egui_winit);
        self.app = Some(app);
    }

    fn user_event(&mut self, el: &ActiveEventLoop, event: SoftwareEvent) {
        let SoftwareEvent::Repaint { when } = event;
        let now = Instant::now();
        if when <= now {
            if let Some(window) = self.window.as_ref() {
                window.request_redraw();
            }
        } else {
            self.next_repaint_at = Some(match self.next_repaint_at {
                Some(prev) => prev.min(when),
                None => when,
            });
            el.set_control_flow(ControlFlow::WaitUntil(self.next_repaint_at.unwrap()));
        }
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        if matches!(event, WindowEvent::CloseRequested) {
            el.exit();
            return;
        }

        if matches!(event, WindowEvent::RedrawRequested) {
            self.render_redraw(el);
            return;
        }

        if matches!(
            event,
            WindowEvent::Resized(_)
                | WindowEvent::ScaleFactorChanged { .. }
                | WindowEvent::Focused(true)
                | WindowEvent::Occluded(false)
        ) {
            self.force_full_blit = true;
        }

        if let (Some(window), Some(egui_winit)) = (self.window.as_ref(), self.egui_winit.as_mut()) {
            let resp = egui_winit.on_window_event(window, &event);
            if resp.repaint {
                window.request_redraw();
            }
        }
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        if let Some(when) = self.next_repaint_at {
            if Instant::now() >= when {
                self.next_repaint_at = None;
                if let Some(window) = self.window.as_ref() {
                    window.request_redraw();
                }
            } else {
                el.set_control_flow(ControlFlow::WaitUntil(when));
                return;
            }
        }
        el.set_control_flow(ControlFlow::Wait);
    }
}

fn rect_pts_to_px(rect: egui::Rect, ppp: f32, max_w: usize, max_h: usize) -> [usize; 4] {
    let x0 = ((rect.min.x * ppp).floor().max(0.0) as usize).min(max_w);
    let y0 = ((rect.min.y * ppp).floor().max(0.0) as usize).min(max_h);
    let x1 = ((rect.max.x * ppp).ceil().max(0.0) as usize).min(max_w);
    let y1 = ((rect.max.y * ppp).ceil().max(0.0) as usize).min(max_h);
    [x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0)]
}

fn union_px_rects(a: Option<[usize; 4]>, b: Option<[usize; 4]>) -> Option<[usize; 4]> {
    match (a, b) {
        (None, None) => None,
        (Some(r), None) | (None, Some(r)) => Some(r),
        (Some([ax, ay, aw, ah]), Some([bx, by, bw, bh])) => {
            let x0 = ax.min(bx);
            let y0 = ay.min(by);
            let x1 = (ax + aw).max(bx + bw);
            let y1 = (ay + ah).max(by + bh);
            Some([x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0)])
        }
    }
}

/// Runs RustRDP using the direct-blit Win32 GDI software host (`softbuffer` + `present_with_damage`
/// + `EguiSoftwareRender` for UI chrome). Delivers near-native `mstsc` frame rates inside GPU-less
/// Windows RDP sessions and servers.
pub fn run_direct_software_gui(
    args: CliArgs,
    graphics_info: RuntimeGraphicsInfo,
    viewport_builder: ViewportBuilder,
) -> Result<()> {
    let event_loop: EventLoop<SoftwareEvent> = EventLoop::with_user_event()
        .build()
        .map_err(|e| RdpClientError::Window(format!("event loop failed: {e}")))?;

    let softbuffer_ctx = softbuffer::Context::new(event_loop.owned_display_handle())
        .map_err(|e| RdpClientError::Window(format!("softbuffer context failed: {e}")))?;

    let egui_ctx = egui::Context::default();
    let proxy = event_loop.create_proxy();
    egui_ctx.set_request_repaint_callback(move |info| {
        let when = Instant::now() + info.delay;
        let _ = proxy.send_event(SoftwareEvent::Repaint { when });
    });

    let mut host = SoftwareHostApp::new(args, graphics_info, viewport_builder, egui_ctx, softbuffer_ctx);
    event_loop
        .run_app(&mut host)
        .map_err(|e| RdpClientError::Window(format!("software event loop error: {e}")))?;

    if let Some(err) = host.fatal_error {
        return Err(RdpClientError::Window(err));
    }
    Ok(())
}
