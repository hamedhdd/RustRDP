use std::sync::Mutex;

use ironrdp::cliprdr::backend::{ClipboardMessage, ClipboardMessageProxy, CliprdrBackendFactory};
use tokio::sync::mpsc;
#[cfg(windows)]
use tracing::error;
#[cfg(not(windows))]
use tracing::warn;

/// Routes OS clipboard events from the GUI thread into the currently active RDP session.
#[derive(Debug, Default)]
pub struct SharedClipboardProxy {
    active_tx: std::sync::Arc<Mutex<Option<mpsc::UnboundedSender<ClipboardMessage>>>>,
}

impl SharedClipboardProxy {
    pub fn new() -> (
        Self,
        std::sync::Arc<Mutex<Option<mpsc::UnboundedSender<ClipboardMessage>>>>,
    ) {
        let slot = std::sync::Arc::new(Mutex::new(None));
        (
            Self {
                active_tx: slot.clone(),
            },
            slot,
        )
    }
}

impl ClipboardMessageProxy for SharedClipboardProxy {
    fn send_clipboard_message(&self, message: ClipboardMessage) {
        if let Ok(guard) = self.active_tx.lock() {
            if let Some(ref tx) = *guard {
                let _ = tx.send(message);
            }
        }
    }
}

/// Platform clipboard host kept alive on the GUI thread.
pub struct NativeClipboardHost {
    #[cfg(windows)]
    inner: Option<ironrdp_cliprdr_native::WinClipboard>,
    #[cfg(not(windows))]
    inner: Option<ironrdp_cliprdr_native::StubClipboard>,
    active_tx: std::sync::Arc<Mutex<Option<mpsc::UnboundedSender<ClipboardMessage>>>>,
}

impl NativeClipboardHost {
    pub fn new() -> Self {
        let (proxy, active_tx) = SharedClipboardProxy::new();

        #[cfg(windows)]
        let inner = match ironrdp_cliprdr_native::WinClipboard::new(proxy) {
            Ok(cb) => Some(cb),
            Err(err) => {
                error!(error = %err, "failed to initialize Windows native clipboard monitor");
                None
            }
        };

        #[cfg(not(windows))]
        let inner = {
            let _ = proxy;
            warn!("native clipboard monitor is currently Windows-only; using stub clipboard");
            Some(ironrdp_cliprdr_native::StubClipboard)
        };

        Self { inner, active_tx }
    }

    /// Attaches a session's clipboard channel and returns a `Send` backend factory
    /// for creating the `CliprdrClient` static virtual channel.
    pub fn attach_session(
        &self,
        tx: mpsc::UnboundedSender<ClipboardMessage>,
    ) -> Option<Box<dyn CliprdrBackendFactory + Send>> {
        if let Ok(mut guard) = self.active_tx.lock() {
            *guard = Some(tx);
        }

        #[cfg(windows)]
        {
            self.inner.as_ref().map(|cb| cb.backend_factory())
        }

        #[cfg(not(windows))]
        {
            self.inner
                .as_ref()
                .map(|cb| Box::new(cb.backend_factory()) as Box<dyn CliprdrBackendFactory + Send>)
        }
    }

    /// Detaches the active session when disconnected.
    pub fn detach_session(&self) {
        if let Ok(mut guard) = self.active_tx.lock() {
            *guard = None;
        }
    }
}
