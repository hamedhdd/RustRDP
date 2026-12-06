use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::Arc;

use ironrdp::pdu::input::fast_path::FastPathInputEvent;
use softbuffer::{Context, Surface};
use tokio::sync::{mpsc, watch};
use tracing::{error, info};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::window::{Window, WindowId};

use crate::error::{RdpClientError, Result};
use crate::input::InputTranslator;
use crate::renderer::FrameSnapshot;

/// Custom event sent from the async RDP session task to wake up the `winit` event loop.
#[derive(Debug, Clone, Copy)]
pub enum RdpUiEvent {
    FrameUpdated,
    SessionEnded,
}

/// Desktop window application rendering the remote framebuffer via `softbuffer`.
pub struct RdpWindowApp {
    title: String,
    initial_width: u16,
    initial_height: u16,
    frame_rx: watch::Receiver<Option<Arc<FrameSnapshot>>>,
    input_tx: mpsc::UnboundedSender<Vec<FastPathInputEvent>>,
    translator: InputTranslator,
    window: Option<Rc<Window>>,
    surface: Option<Surface<Rc<Window>, Rc<Window>>>,
    pixel_scratch: Vec<u32>,
}

impl RdpWindowApp {
    pub fn new(
        title: String,
        initial_width: u16,
        initial_height: u16,
        frame_rx: watch::Receiver<Option<Arc<FrameSnapshot>>>,
        input_tx: mpsc::UnboundedSender<Vec<FastPathInputEvent>>,
    ) -> Self {
        Self {
            title,
            initial_width,
            initial_height,
            frame_rx,
            input_tx,
            translator: InputTranslator::default(),
            window: None,
            surface: None,
            pixel_scratch: Vec::new(),
        }
    }

    fn send_input(&self, events: Vec<FastPathInputEvent>) {
        if !events.is_empty() {
            let _ = self.input_tx.send(events);
        }
    }

    fn render_latest_frame(&mut self) {
        let Some(window) = self.window.as_ref() else {
            return;
        };
        let Some(surface) = self.surface.as_mut() else {
            return;
        };

        let snapshot = self.frame_rx.borrow_and_update().clone();
        let Some(frame) = snapshot else {
            return;
        };

        let Some(w) = NonZeroU32::new(u32::from(frame.width)) else {
            return;
        };
        let Some(h) = NonZeroU32::new(u32::from(frame.height)) else {
            return;
        };

        if let Err(e) = surface.resize(w, h) {
            error!(error = %e, "failed to resize softbuffer surface");
            return;
        }

        let mut buffer = match surface.buffer_mut() {
            Ok(buf) => buf,
            Err(e) => {
                error!(error = %e, "failed to acquire softbuffer");
                return;
            }
        };

        frame.to_argb_u32(&mut self.pixel_scratch);
        let copy_len = buffer.len().min(self.pixel_scratch.len());
        buffer[..copy_len].copy_from_slice(&self.pixel_scratch[..copy_len]);

        if let Err(e) = buffer.present() {
            error!(error = %e, "failed to present softbuffer frame");
        }
        let _ = window;
    }
}

impl ApplicationHandler<RdpUiEvent> for RdpWindowApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        let attrs = Window::default_attributes()
            .with_title(&self.title)
            .with_inner_size(LogicalSize::new(
                f64::from(self.initial_width),
                f64::from(self.initial_height),
            ))
            .with_resizable(false);

        match event_loop.create_window(attrs) {
            Ok(win) => {
                let win = Rc::new(win);
                let context = match Context::new(win.clone()) {
                    Ok(ctx) => ctx,
                    Err(e) => {
                        error!(error = %e, "failed to create softbuffer context");
                        event_loop.exit();
                        return;
                    }
                };
                let surface = match Surface::new(&context, win.clone()) {
                    Ok(s) => s,
                    Err(e) => {
                        error!(error = %e, "failed to create softbuffer surface");
                        event_loop.exit();
                        return;
                    }
                };

                self.window = Some(win);
                self.surface = Some(surface);
                info!("opened pure-Rust RDP window");
            }
            Err(e) => {
                error!(error = %e, "failed to create winit window");
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: RdpUiEvent) {
        match event {
            RdpUiEvent::FrameUpdated => {
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            RdpUiEvent::SessionEnded => {
                info!("RDP session ended; closing window");
                event_loop.exit();
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => {
                info!("window close requested");
                event_loop.exit();
            }
            WindowEvent::RedrawRequested => {
                self.render_latest_frame();
            }
            WindowEvent::CursorMoved { position, .. } => {
                let x = position.x.round().clamp(0.0, f64::from(self.initial_width - 1)) as u16;
                let y = position.y.round().clamp(0.0, f64::from(self.initial_height - 1)) as u16;
                let events = self.translator.on_cursor_moved(x, y);
                self.send_input(events);
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let events = self.translator.on_mouse_button(button, state);
                self.send_input(events);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let events = self.translator.on_mouse_wheel(delta);
                self.send_input(events);
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let events = self
                    .translator
                    .on_keyboard_input(event.physical_key, event.state);
                self.send_input(events);
            }
            _ => {}
        }
    }
}

/// Creates a `winit` event loop with `RdpUiEvent` wakeup proxy.
pub fn create_event_loop() -> Result<(EventLoop<RdpUiEvent>, EventLoopProxy<RdpUiEvent>)> {
    let event_loop = EventLoop::<RdpUiEvent>::with_user_event()
        .build()
        .map_err(|e| RdpClientError::Window(e.to_string()))?;
    let proxy = event_loop.create_proxy();
    Ok((event_loop, proxy))
}

/// Runs the `winit` event loop on the main thread.
pub fn run_window_loop(
    event_loop: EventLoop<RdpUiEvent>,
    app: &mut RdpWindowApp,
) -> Result<()> {
    event_loop
        .run_app(app)
        .map_err(|e| RdpClientError::Window(e.to_string()))
}
