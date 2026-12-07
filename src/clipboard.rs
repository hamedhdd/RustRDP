use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use ironrdp::cliprdr::backend::{ClipboardMessage, CliprdrBackend, CliprdrBackendFactory};
use ironrdp::cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags, FileContentsRequest,
    FileContentsResponse, FormatDataRequest, FormatDataResponse, LockDataId,
};
use ironrdp::core::{impl_as_any, IntoOwned as _};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// Shared clipboard state bridging the local OS clipboard and an active RDP `CLIPRDR` channel.
#[derive(Debug, Default)]
pub struct ClipboardSharedState {
    /// Cached UTF-16LE (NUL-terminated) text from the local clipboard for serving remote paste requests.
    local_utf16_nul: Mutex<Vec<u8>>,
    /// Last observed OS clipboard sequence number (prevents echoing remote-copied text back to the server).
    last_seq: AtomicU32,
    /// Set to `true` once `CLIPRDR` finishes `MonitorReady` -> `FormatListResponse::Ok`.
    channel_ready: AtomicBool,
    /// Expected format of an in-flight eager `FormatDataRequest` sent to the remote server.
    pending_remote_format: Mutex<Option<ClipboardFormatId>>,
}

impl ClipboardSharedState {
    pub fn new() -> Self {
        Self {
            local_utf16_nul: Mutex::new(Vec::new()),
            last_seq: AtomicU32::new(os_clipboard_sequence_number()),
            channel_ready: AtomicBool::new(false),
            pending_remote_format: Mutex::new(None),
        }
    }

    /// Polls the OS clipboard sequence number; if the user copied new local text,
    /// caches its UTF-16LE payload and returns the `ClipboardFormat` list to announce to the remote PC.
    pub fn poll_local_clipboard_change(&self) -> Option<Vec<ClipboardFormat>> {
        if !self.channel_ready.load(Ordering::Acquire) {
            return None;
        }
        let seq = os_clipboard_sequence_number();
        let prev = self.last_seq.load(Ordering::Acquire);
        if seq == 0 || seq == prev {
            return None;
        }
        self.last_seq.store(seq, Ordering::Release);

        let utf16 = read_os_clipboard_utf16_nul()?;
        if let Ok(mut cache) = self.local_utf16_nul.lock() {
            *cache = utf16;
        }
        Some(standard_text_formats())
    }
}

fn standard_text_formats() -> Vec<ClipboardFormat> {
    vec![
        ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT),
        ClipboardFormat::new(ClipboardFormatId::CF_TEXT),
    ]
}

/// Pure-Rust `CliprdrBackend` that performs eager Remote->Local clipboard sync (avoiding
/// Win32 `WM_RENDERFORMAT` deadlocks) and reliable sequence-number Local->Remote sync
/// (avoiding hidden-window `WM_ACTIVATE` bugs in `ironrdp-cliprdr-native`).
#[derive(Debug)]
struct DirectCliprdrBackend {
    tx: mpsc::UnboundedSender<ClipboardMessage>,
    state: Arc<ClipboardSharedState>,
}

impl_as_any!(DirectCliprdrBackend);

impl CliprdrBackend for DirectCliprdrBackend {
    fn temporary_directory(&self) -> &str {
        ".cliprdr"
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
    }

    fn on_ready(&mut self) {
        self.state.channel_ready.store(true, Ordering::Release);
        info!("CLIPRDR clipboard redirection is ready (bidirectional text sync active)");
    }

    fn on_request_format_list(&mut self) {
        // Always reply to MonitorReady (even with an empty format list if the local clipboard is empty)
        // so the CLIPRDR state machine transitions cleanly to `CliprdrState::Ready`.
        let seq = os_clipboard_sequence_number();
        self.state.last_seq.store(seq, Ordering::Release);

        let formats = if let Some(utf16) = read_os_clipboard_utf16_nul() {
            if let Ok(mut cache) = self.state.local_utf16_nul.lock() {
                *cache = utf16;
            }
            standard_text_formats()
        } else {
            Vec::new()
        };

        let _ = self.tx.send(ClipboardMessage::SendInitiateCopy(formats));
    }

    fn on_process_negotiated_capabilities(&mut self, flags: ClipboardGeneralCapabilityFlags) {
        debug!(?flags, "negotiated CLIPRDR capabilities");
    }

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        // Prefer CF_UNICODETEXT (13), falling back to CF_TEXT (1).
        let chosen = if available_formats
            .iter()
            .any(|f| f.id() == ClipboardFormatId::CF_UNICODETEXT)
        {
            Some(ClipboardFormatId::CF_UNICODETEXT)
        } else if available_formats
            .iter()
            .any(|f| f.id() == ClipboardFormatId::CF_TEXT)
        {
            Some(ClipboardFormatId::CF_TEXT)
        } else {
            None
        };

        if let Some(fmt) = chosen {
            if let Ok(mut pending) = self.state.pending_remote_format.lock() {
                *pending = Some(fmt);
            }
            let _ = self.tx.send(ClipboardMessage::SendInitiatePaste(fmt));
        }
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        let cached = self
            .state
            .local_utf16_nul
            .lock()
            .ok()
            .map(|g| g.clone())
            .filter(|v| !v.is_empty())
            .or_else(read_os_clipboard_utf16_nul);

        let response = match (request.format, cached) {
            (ClipboardFormatId::CF_UNICODETEXT, Some(utf16_nul)) => {
                FormatDataResponse::new_data(utf16_nul)
            }
            (ClipboardFormatId::CF_TEXT, Some(utf16_nul)) => {
                let text = decode_utf16_nul(&utf16_nul);
                let mut bytes = text.into_bytes();
                bytes.push(0);
                FormatDataResponse::new_data(bytes)
            }
            _ => FormatDataResponse::new_error(),
        };

        let _ = self.tx.send(ClipboardMessage::SendFormatData(response));
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        let owned = response.into_owned();
        if owned.is_error() {
            return;
        }
        let expected_fmt = self
            .state
            .pending_remote_format
            .lock()
            .ok()
            .and_then(|mut g| g.take())
            .unwrap_or(ClipboardFormatId::CF_UNICODETEXT);

        let utf16_nul = match expected_fmt {
            ClipboardFormatId::CF_UNICODETEXT => ensure_utf16_nul(owned.data()),
            _ => {
                let s = String::from_utf8_lossy(owned.data());
                encode_utf16_nul(s.trim_end_matches('\0'))
            }
        };

        if write_os_clipboard_utf16_nul(&utf16_nul) {
            // Update cached text & sequence number so the local poller never echoes this back.
            let new_seq = os_clipboard_sequence_number();
            self.state.last_seq.store(new_seq, Ordering::Release);
            if let Ok(mut cache) = self.state.local_utf16_nul.lock() {
                *cache = utf16_nul;
            }
            debug!("synced remote clipboard text to local OS clipboard");
        }
    }

    fn on_file_contents_request(&mut self, _request: FileContentsRequest) {}
    fn on_file_contents_response(&mut self, _response: FileContentsResponse<'_>) {}
    fn on_lock(&mut self, _data_id: LockDataId) {}
    fn on_unlock(&mut self, _data_id: LockDataId) {}
}

struct DirectCliprdrBackendFactory {
    tx: mpsc::UnboundedSender<ClipboardMessage>,
    state: Arc<ClipboardSharedState>,
}

impl CliprdrBackendFactory for DirectCliprdrBackendFactory {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        Box::new(DirectCliprdrBackend {
            tx: self.tx.clone(),
            state: Arc::clone(&self.state),
        })
    }
}

/// Platform clipboard coordinator creating per-session `CLIPRDR` backends and sequence monitors.
#[derive(Default)]
pub struct NativeClipboardHost;

impl NativeClipboardHost {
    pub fn new() -> Self {
        Self
    }

    /// Creates a `CLIPRDR` backend factory + shared local-change monitor for a session.
    pub fn attach_session(
        &self,
        tx: mpsc::UnboundedSender<ClipboardMessage>,
    ) -> (
        Box<dyn CliprdrBackendFactory + Send>,
        Arc<ClipboardSharedState>,
    ) {
        let state = Arc::new(ClipboardSharedState::new());
        let factory = Box::new(DirectCliprdrBackendFactory {
            tx,
            state: Arc::clone(&state),
        });
        (factory, state)
    }

    pub fn detach_session(&self) {}
}

pub fn encode_utf16_nul(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity((text.len() + 1) * 2);
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out.extend_from_slice(&[0u8, 0u8]);
    out
}

pub fn decode_utf16_nul(bytes: &[u8]) -> String {
    let u16s: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&u| u != 0)
        .collect();
    String::from_utf16_lossy(&u16s)
}

fn ensure_utf16_nul(bytes: &[u8]) -> Vec<u8> {
    let even_len = bytes.len() & !1;
    let mut out = bytes[..even_len].to_vec();
    if out.len() < 2 || out[out.len() - 2..] != [0, 0] {
        out.extend_from_slice(&[0, 0]);
    }
    out
}

#[cfg(windows)]
fn os_clipboard_sequence_number() -> u32 {
    use windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber;
    // SAFETY: Pure Win32 query with no pointer arguments.
    unsafe { GetClipboardSequenceNumber() }
}

#[cfg(not(windows))]
fn os_clipboard_sequence_number() -> u32 {
    0
}

#[cfg(windows)]
fn open_clipboard_with_retry() -> bool {
    use windows_sys::Win32::System::DataExchange::OpenClipboard;
    for attempt in 0..6 {
        // SAFETY: Passing null associates the open clipboard with the current task.
        if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
            return true;
        }
        if attempt < 5 {
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
    }
    false
}

#[cfg(windows)]
fn read_os_clipboard_utf16_nul() -> Option<Vec<u8>> {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    const CF_UNICODETEXT: u32 = 13;

    // SAFETY: Standard Win32 clipboard read guarded by OpenClipboard / CloseClipboard.
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
            return None;
        }
        if !open_clipboard_with_retry() {
            return None;
        }
        let result = (|| {
            let handle = GetClipboardData(CF_UNICODETEXT);
            if handle.is_null() {
                return None;
            }
            let size = GlobalSize(handle);
            if size < 2 {
                return None;
            }
            let ptr = GlobalLock(handle) as *const u8;
            if ptr.is_null() {
                return None;
            }
            let slice = std::slice::from_raw_parts(ptr, size);
            // Trim at the first UTF-16 NUL terminator
            let mut end = 0;
            while end + 1 < slice.len() {
                if slice[end] == 0 && slice[end + 1] == 0 {
                    end += 2;
                    break;
                }
                end += 2;
            }
            let data = ensure_utf16_nul(&slice[..end]);
            GlobalUnlock(handle);
            Some(data)
        })();
        CloseClipboard();
        result
    }
}

#[cfg(not(windows))]
fn read_os_clipboard_utf16_nul() -> Option<Vec<u8>> {
    None
}

#[cfg(windows)]
fn write_os_clipboard_utf16_nul(utf16_nul: &[u8]) -> bool {
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

    const CF_UNICODETEXT: u32 = 13;

    if utf16_nul.len() < 2 {
        return false;
    }

    // SAFETY: Standard Win32 clipboard write; on SetClipboardData success Windows owns `hmem`.
    unsafe {
        if !open_clipboard_with_retry() {
            warn!("could not open Windows clipboard to write remote text");
            return false;
        }
        let ok = (|| {
            if EmptyClipboard() == 0 {
                return false;
            }
            let hmem = GlobalAlloc(GMEM_MOVEABLE, utf16_nul.len());
            if hmem.is_null() {
                return false;
            }
            let dst = GlobalLock(hmem) as *mut u8;
            if dst.is_null() {
                GlobalFree(hmem);
                return false;
            }
            std::ptr::copy_nonoverlapping(utf16_nul.as_ptr(), dst, utf16_nul.len());
            GlobalUnlock(hmem);
            if SetClipboardData(CF_UNICODETEXT, hmem).is_null() {
                GlobalFree(hmem);
                return false;
            }
            true
        })();
        CloseClipboard();
        ok
    }
}

#[cfg(not(windows))]
fn write_os_clipboard_utf16_nul(_utf16_nul: &[u8]) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_utf16_nul_clipboard_text() {
        let encoded = encode_utf16_nul("Hello RustRDP — سلام");
        assert!(encoded.ends_with(&[0, 0]));
        assert_eq!(decode_utf16_nul(&encoded), "Hello RustRDP — سلام");
    }
}
