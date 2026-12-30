use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use ironrdp::cliprdr::backend::{CliprdrBackend, CliprdrBackendFactory};
use ironrdp::cliprdr::pdu::{
    ClipboardFileAttributes, ClipboardFormat, ClipboardFormatId, ClipboardFormatName,
    ClipboardGeneralCapabilityFlags, FileContentsFlags, FileContentsRequest, FileContentsResponse,
    FileDescriptor, FormatDataRequest, FormatDataResponse, LockDataId, PackedFileList,
};
use ironrdp::core::{decode, encode_vec, impl_as_any, IntoOwned as _};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// Custom registered CLIPRDR format ID announced for `FileGroupDescriptorW`.
const FILE_GROUP_DESCRIPTOR_W_ID: u32 = 0xC001;
const FILE_GROUP_DESCRIPTOR_W_NAME: &str = "FileGroupDescriptorW";
/// Win32 `FD_PROGRESSUI` (0x00004000): instructs remote Windows Explorer to display
/// the native file copy progress dialog while streaming `FileContentsRequest` chunks.
const FD_PROGRESSUI: u32 = 0x0000_4000;
const FILE_DESCRIPTOR_WIRE_SIZE: usize = 592;
const DOWNLOAD_CHUNK_SIZE: u32 = 512 * 1024; // 512 KiB per FileContentsRequest
const MAX_UPLOAD_CHUNK_SIZE: usize = 8 * 1024 * 1024; // 8 MiB safety cap per read
const MAX_AUTO_DOWNLOAD_TOTAL_BYTES: u64 = 256 * 1024 * 1024; // 256 MiB cap for eager remote file staging

/// Actions sent from the clipboard backend/poller into `session.rs` to transmit over `CLIPRDR`.
#[derive(Debug)]
pub enum ClipAction {
    InitiateCopy(Vec<ClipboardFormat>),
    FormatData(FormatDataResponse<'static>),
    InitiatePaste(ClipboardFormatId),
    FileContentsResponse(FileContentsResponse<'static>),
    FileContentsRequest(FileContentsRequest),
}

#[derive(Debug, Clone)]
struct LocalFileEntry {
    relative_name: String,
    full_path: PathBuf,
    is_dir: bool,
    size: u64,
    filetime: u64,
}

#[derive(Debug)]
struct PendingDownloadFile {
    index: u32,
    dest_path: PathBuf,
    expected_size: Option<u64>,
    offset: u64,
    need_size_query: bool,
}

#[derive(Debug)]
struct RemoteDownloadState {
    top_level_paths: Vec<PathBuf>,
    queue: VecDeque<PendingDownloadFile>,
    active: Option<PendingDownloadFile>,
    next_stream_id: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingPasteKind {
    UnicodeText,
    AnsiText,
    Dib(ClipboardFormatId),
    Png,
    FileList,
}

const MAX_IMAGE_BYTES: usize = 128 * 1024 * 1024;

// CLIPRDR transports packed DIBs. CF_BITMAP is a process-local handle.
fn remote_image_format(
    formats: &[ClipboardFormat],
) -> Option<(ClipboardFormatId, PendingPasteKind)> {
    for id in [ClipboardFormatId::CF_DIB, ClipboardFormatId::CF_DIBV5] {
        if formats.iter().any(|f| f.id() == id) {
            return Some((id, PendingPasteKind::Dib(id)));
        }
    }
    // Registered formats have different IDs on each machine.
    formats.iter().find_map(|f| {
        let name = f.name.as_ref()?.value();
        (name.eq_ignore_ascii_case("PNG") || name.eq_ignore_ascii_case("image/png"))
            .then_some((f.id(), PendingPasteKind::Png))
    })
}

// Check the header and padded scanlines before replacing the local clipboard.
fn valid_screenshot_dib(format: ClipboardFormatId, data: &[u8]) -> bool {
    if !(40..=MAX_IMAGE_BYTES).contains(&data.len()) {
        return false;
    }
    let field = |i: usize| u32::from_le_bytes(data[i..i + 4].try_into().unwrap());
    let header = field(0) as usize;
    let width = field(4) as i32;
    let height = (field(8) as i32).unsigned_abs();
    let planes = u16::from_le_bytes([data[12], data[13]]);
    let bits = u16::from_le_bytes([data[14], data[15]]);
    if !matches!(header, 40 | 108 | 124)
        || (format == ClipboardFormatId::CF_DIBV5 && header != 124)
        || width <= 0
        || height == 0
        || planes != 1
        || !matches!(bits, 24 | 32)
    {
        return false;
    }
    let masks = match field(16) {
        0 => 0, // BI_RGB
        3 if bits == 32 => {
            if header == 40 {
                12
            } else {
                0
            }
        } // BI_BITFIELDS
        _ => return false,
    };
    let offset = header as u64 + masks + 4 * u64::from(field(32));
    let stride = (width as u64 * u64::from(bits)).div_ceil(32) * 4;
    offset <= data.len() as u64 && stride <= (data.len() as u64 - offset) / u64::from(height)
}

// Make ordinary BGRX screenshots unambiguous to applications that interpret
// the reserved fourth byte as alpha. Preserve formats with explicit alpha,
// color profiles or nonstandard channel masks.
fn opaque_screenshot_dib(format: ClipboardFormatId, data: &[u8]) -> Option<Vec<u8>> {
    if !valid_screenshot_dib(format, data) || data[14] != 32 {
        return None;
    }
    let field = |i: usize| u32::from_le_bytes(data[i..i + 4].try_into().unwrap());
    let header = field(0) as usize;
    if field(32) != 0 || (header >= 108 && field(52) != 0) || (header == 124 && field(116) != 0) {
        return None;
    }
    let mut offset = header;
    if field(16) == 3 {
        if [field(40), field(44), field(48)] != [0xff0000, 0xff00, 0xff] {
            return None;
        }
        if header == 40 {
            offset += 12;
        }
    }
    let width = field(4) as usize;
    let height = (field(8) as i32).unsigned_abs() as usize;
    let stride = (width * 3).next_multiple_of(4);
    let mut dib = vec![0; 40 + stride * height];
    dib[..4].copy_from_slice(&40u32.to_le_bytes());
    dib[4..12].copy_from_slice(&data[4..12]);
    dib[12] = 1;
    dib[14] = 24;
    dib[20..24].copy_from_slice(&((stride * height) as u32).to_le_bytes());
    for (src, dst) in data[offset..]
        .chunks_exact(width * 4)
        .zip(dib[40..].chunks_exact_mut(stride))
    {
        for (pixel, out) in src.chunks_exact(4).zip(dst.chunks_exact_mut(3)) {
            out.copy_from_slice(&pixel[..3]);
        }
    }
    Some(dib)
}

// PNG-only sources need a standard Windows bitmap for apps such as Paint.
fn png_to_dib(data: &[u8]) -> Option<Vec<u8>> {
    use image::ImageDecoder;
    if data.len() > MAX_IMAGE_BYTES {
        return None;
    }
    let decoder = image::codecs::png::PngDecoder::new(std::io::Cursor::new(data)).ok()?;
    let (width, height) = decoder.dimensions();
    let pixels = u64::from(width) * u64::from(height);
    if pixels > (MAX_IMAGE_BYTES as u64 - 40) / 4 || decoder.total_bytes() > MAX_IMAGE_BYTES as u64
    {
        return None;
    }
    let rgba = image::DynamicImage::from_decoder(decoder)
        .ok()?
        .into_rgba8();
    let stride = (width as usize * 3).next_multiple_of(4);
    let size = stride * height as usize;
    let mut dib = Vec::with_capacity(40 + size);
    dib.extend_from_slice(&40u32.to_le_bytes());
    dib.extend_from_slice(&width.to_le_bytes());
    dib.extend_from_slice(&height.to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes());
    dib.extend_from_slice(&24u16.to_le_bytes());
    dib.resize(40, 0); // BITMAPINFOHEADER, BI_RGB
    dib[20..24].copy_from_slice(&(size as u32).to_le_bytes());
    for row in rgba.rows().rev() {
        let row_end = dib.len() + stride;
        for pixel in row {
            let [r, g, b, _] = pixel.0;
            dib.extend_from_slice(&[b, g, r]);
        }
        dib.resize(row_end, 0);
    }
    Some(dib)
}

// Windows 11 Snipping Tool can send a screenshot as a virtual PNG file.
// Offer pixels as well as the original file, without interpreting folders or batches.
#[cfg(any(windows, test))]
fn staged_png_dib(paths: &[PathBuf]) -> Option<Vec<u8>> {
    let [path] = paths else { return None };
    if !path.extension()?.eq_ignore_ascii_case("png") {
        return None;
    }
    let file = File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_IMAGE_BYTES as u64 {
        return None;
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    png_to_dib(&bytes)
}

/// Shared clipboard state bridging the local OS clipboard and an active RDP `CLIPRDR` channel.
#[derive(Debug, Default)]
pub struct ClipboardSharedState {
    local_utf16_nul: Mutex<Vec<u8>>,
    local_dib: Mutex<Option<Vec<u8>>>,
    local_files: Mutex<Vec<LocalFileEntry>>,
    cached_upload_file: Mutex<Option<(u32, File)>>,
    last_seq: AtomicU32,
    channel_ready: AtomicBool,
    pending_paste: Mutex<VecDeque<PendingPasteKind>>,
    remote_download: Mutex<Option<RemoteDownloadState>>,
}

impl ClipboardSharedState {
    pub fn new() -> Self {
        Self {
            local_utf16_nul: Mutex::new(Vec::new()),
            local_dib: Mutex::default(),
            local_files: Mutex::new(Vec::new()),
            cached_upload_file: Mutex::new(None),
            last_seq: AtomicU32::new(os_clipboard_sequence_number()),
            channel_ready: AtomicBool::new(false),
            pending_paste: Mutex::default(),
            remote_download: Mutex::new(None),
        }
    }

    /// Polls the OS clipboard sequence number; if the user copied files, images or text,
    /// caches the payload and returns the `ClipboardFormat` list to announce to the remote PC.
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
        self.snapshot_local_clipboard()
    }

    fn snapshot_local_clipboard(&self) -> Option<Vec<ClipboardFormat>> {
        self.local_dib.lock().ok()?.take();
        // 1. Check for copied files/folders (`CF_HDROP`) first
        if let Some(paths) = read_os_clipboard_hdrop() {
            let entries = collect_local_file_entries(&paths);
            if !entries.is_empty() {
                if let Ok(mut fh) = self.cached_upload_file.lock() {
                    *fh = None;
                }
                if let Ok(mut f) = self.local_files.lock() {
                    *f = entries;
                }
                if let Ok(mut t) = self.local_utf16_nul.lock() {
                    t.clear();
                }
                return Some(vec![file_group_descriptor_format()]);
            }
        }

        // Cache the advertised snapshot so delayed requests cannot read a later copy.
        if let Some(dib) = read_os_clipboard_dib() {
            return Some(self.cache_local_dib(dib));
        }

        // 3. Otherwise check for copied Unicode text (`CF_UNICODETEXT`)
        if let Some(utf16) = read_os_clipboard_utf16_nul() {
            if let Ok(mut t) = self.local_utf16_nul.lock() {
                *t = utf16;
            }
            if let Ok(mut f) = self.local_files.lock() {
                f.clear();
            }
            return Some(standard_text_formats());
        }

        None
    }

    fn cache_local_dib(&self, dib: Vec<u8>) -> Vec<ClipboardFormat> {
        if let Ok(mut image) = self.local_dib.lock() {
            *image = Some(dib);
        }
        if let Ok(mut text) = self.local_utf16_nul.lock() {
            text.clear();
        }
        if let Ok(mut files) = self.local_files.lock() {
            files.clear();
        }
        if let Ok(mut file) = self.cached_upload_file.lock() {
            *file = None;
        }
        vec![ClipboardFormat::new(ClipboardFormatId::CF_DIB)]
    }
}

fn file_group_descriptor_format() -> ClipboardFormat {
    ClipboardFormat::new(ClipboardFormatId::new(FILE_GROUP_DESCRIPTOR_W_ID))
        .with_name(ClipboardFormatName::new(FILE_GROUP_DESCRIPTOR_W_NAME))
}

fn standard_text_formats() -> Vec<ClipboardFormat> {
    vec![
        ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT),
        ClipboardFormat::new(ClipboardFormatId::CF_TEXT),
    ]
}

/// Pure-Rust `CliprdrBackend` supporting bidirectional text (`CF_UNICODETEXT`/`CF_TEXT`)
/// and screenshots, plus file/folder (`FileGroupDescriptorW` + `FileContentsRequest`/`Response` + `CF_HDROP`) sync.
#[derive(Debug)]
struct DirectCliprdrBackend {
    tx: mpsc::UnboundedSender<ClipAction>,
    state: Arc<ClipboardSharedState>,
}

impl_as_any!(DirectCliprdrBackend);

impl DirectCliprdrBackend {
    fn write_remote_image(&self, format: ClipboardFormatId, data: &[u8]) {
        let opaque = opaque_screenshot_dib(format, data);
        let (format, data) = match opaque.as_deref() {
            Some(bytes) => (ClipboardFormatId::CF_DIB, bytes),
            None => (format, data),
        };
        if write_os_clipboard_raw(format.value(), data) {
            if let Ok(mut cached) = self.state.local_dib.lock() {
                cached.take();
            }
            self.state
                .last_seq
                .store(os_clipboard_sequence_number(), Ordering::Release);
        } else {
            warn!("failed to write remote image to the local clipboard");
        }
    }

    fn pump_next_remote_download(&self) {
        let mut guard = match self.state.remote_download.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        let Some(dl) = guard.as_mut() else {
            return;
        };

        if dl.active.is_none() {
            dl.active = dl.queue.pop_front();
        }

        if let Some(active) = dl.active.as_ref() {
            dl.next_stream_id = dl.next_stream_id.wrapping_add(1).max(1);
            let stream_id = dl.next_stream_id;
            let req = if active.need_size_query {
                FileContentsRequest {
                    stream_id,
                    index: active.index,
                    flags: FileContentsFlags::SIZE,
                    position: 0,
                    requested_size: 8,
                    data_id: None,
                }
            } else {
                let remaining = active
                    .expected_size
                    .map(|sz| sz.saturating_sub(active.offset))
                    .unwrap_or(u64::from(DOWNLOAD_CHUNK_SIZE));
                let chunk = remaining.min(u64::from(DOWNLOAD_CHUNK_SIZE)) as u32;
                FileContentsRequest {
                    stream_id,
                    index: active.index,
                    flags: FileContentsFlags::DATA,
                    position: active.offset,
                    requested_size: chunk.max(1),
                    data_id: None,
                }
            };
            let _ = self.tx.send(ClipAction::FileContentsRequest(req));
        } else {
            // All files downloaded! Put staged top-level paths onto local Windows clipboard as CF_HDROP.
            let top_paths = std::mem::take(&mut dl.top_level_paths);
            *guard = None;
            drop(guard);

            if !top_paths.is_empty() && write_os_clipboard_hdrop(&top_paths) {
                let new_seq = os_clipboard_sequence_number();
                self.state.last_seq.store(new_seq, Ordering::Release);
                info!(
                    count = top_paths.len(),
                    "synced remote copied file(s) to local Windows clipboard"
                );
            }
        }
    }
}

impl CliprdrBackend for DirectCliprdrBackend {
    fn temporary_directory(&self) -> &str {
        ".cliprdr"
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
            | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
            | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS
            | ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED
    }

    fn on_ready(&mut self) {
        self.state.channel_ready.store(true, Ordering::Release);
        info!("CLIPRDR clipboard redirection is ready (text, images and files)");
    }

    fn on_request_format_list(&mut self) {
        let seq = os_clipboard_sequence_number();
        self.state.last_seq.store(seq, Ordering::Release);
        let formats = self.state.snapshot_local_clipboard().unwrap_or_default();
        let _ = self.tx.send(ClipAction::InitiateCopy(formats));
    }

    fn on_process_negotiated_capabilities(&mut self, flags: ClipboardGeneralCapabilityFlags) {
        debug!(?flags, "negotiated CLIPRDR capabilities");
    }

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        // A snip can advertise both image data and a virtual file.
        let chosen = if let Some(image) = remote_image_format(available_formats) {
            Some(image)
        } else if let Some(file_fmt) = available_formats.iter().find(|f| {
            f.name
                .as_ref()
                .is_some_and(|n| n.value().eq_ignore_ascii_case(FILE_GROUP_DESCRIPTOR_W_NAME))
        }) {
            Some((file_fmt.id(), PendingPasteKind::FileList))
        } else if available_formats
            .iter()
            .any(|f| f.id() == ClipboardFormatId::CF_UNICODETEXT)
        {
            Some((
                ClipboardFormatId::CF_UNICODETEXT,
                PendingPasteKind::UnicodeText,
            ))
        } else if available_formats
            .iter()
            .any(|f| f.id() == ClipboardFormatId::CF_TEXT)
        {
            Some((ClipboardFormatId::CF_TEXT, PendingPasteKind::AnsiText))
        } else {
            None
        };

        if let Some((fmt_id, kind)) = chosen {
            if let Ok(mut p) = self.state.pending_paste.lock() {
                p.push_back(kind);
            }
            let _ = self.tx.send(ClipAction::InitiatePaste(fmt_id));
        }
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        if request.format == ClipboardFormatId::CF_DIB {
            let response = self
                .state
                .local_dib
                .lock()
                .ok()
                .and_then(|image| image.clone())
                .map(FormatDataResponse::new_data)
                .unwrap_or_else(FormatDataResponse::new_error);
            let _ = self.tx.send(ClipAction::FormatData(response));
            return;
        }
        if request.format == ClipboardFormatId::new(FILE_GROUP_DESCRIPTOR_W_ID) {
            let descriptors: Vec<FileDescriptor> = self
                .state
                .local_files
                .lock()
                .ok()
                .map(|entries| {
                    entries
                        .iter()
                        .map(|e| FileDescriptor {
                            attributes: Some(if e.is_dir {
                                ClipboardFileAttributes::DIRECTORY
                            } else {
                                ClipboardFileAttributes::ARCHIVE
                            }),
                            last_write_time: Some(e.filetime),
                            file_size: if e.is_dir { None } else { Some(e.size) },
                            name: e.relative_name.clone(),
                        })
                        .collect()
                })
                .unwrap_or_default();

            let response = if descriptors.is_empty() {
                FormatDataResponse::new_error()
            } else {
                let packed = PackedFileList { files: descriptors };
                match encode_packed_file_list_with_progress(&packed) {
                    Ok(bytes) => FormatDataResponse::new_data(bytes),
                    Err(err) => {
                        warn!(error = %err, "failed to encode PackedFileList");
                        FormatDataResponse::new_error()
                    }
                }
            };
            let _ = self.tx.send(ClipAction::FormatData(response));
            return;
        }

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

        let _ = self.tx.send(ClipAction::FormatData(response));
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        // Responses have no format ID. Consume them in request order and ignore
        // obsolete copies if a newer clipboard offer is already pending.
        let Some(kind) = self.state.pending_paste.lock().ok().and_then(|mut queue| {
            let kind = queue.pop_front()?;
            queue.is_empty().then_some(kind)
        }) else {
            return;
        };
        if response.is_error() {
            return;
        }

        match kind {
            PendingPasteKind::Dib(format) => {
                if valid_screenshot_dib(format, response.data()) {
                    self.write_remote_image(format, response.data());
                } else {
                    warn!("invalid or oversized remote clipboard bitmap");
                }
            }
            PendingPasteKind::Png => {
                if let Some(dib) = png_to_dib(response.data()) {
                    self.write_remote_image(ClipboardFormatId::CF_DIB, &dib);
                } else {
                    warn!("invalid or oversized remote clipboard PNG");
                }
            }
            PendingPasteKind::UnicodeText => {
                let utf16_nul = ensure_utf16_nul(response.data());
                if write_os_clipboard_utf16_nul(&utf16_nul) {
                    let new_seq = os_clipboard_sequence_number();
                    self.state.last_seq.store(new_seq, Ordering::Release);
                    if let Ok(mut cache) = self.state.local_utf16_nul.lock() {
                        *cache = utf16_nul;
                    }
                }
            }
            PendingPasteKind::AnsiText => {
                let s = String::from_utf8_lossy(response.data());
                let utf16_nul = encode_utf16_nul(s.trim_end_matches('\0'));
                if write_os_clipboard_utf16_nul(&utf16_nul) {
                    let new_seq = os_clipboard_sequence_number();
                    self.state.last_seq.store(new_seq, Ordering::Release);
                    if let Ok(mut cache) = self.state.local_utf16_nul.lock() {
                        *cache = utf16_nul;
                    }
                }
            }
            PendingPasteKind::FileList => {
                let packed: PackedFileList = match decode(response.data()) {
                    Ok(p) => p,
                    Err(err) => {
                        warn!(error = %err, "failed to decode remote FileGroupDescriptorW");
                        return;
                    }
                };
                if packed.files.is_empty() {
                    return;
                }

                let total_known_bytes: u64 = packed
                    .files
                    .iter()
                    .filter_map(|f| f.file_size)
                    .fold(0u64, u64::saturating_add);
                if total_known_bytes > MAX_AUTO_DOWNLOAD_TOTAL_BYTES {
                    warn!(
                        bytes = total_known_bytes,
                        limit = MAX_AUTO_DOWNLOAD_TOTAL_BYTES,
                        "remote clipboard file batch exceeds 256 MiB auto-stage limit; skipping"
                    );
                    return;
                }

                let stamp = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                let stage_root = std::env::temp_dir()
                    .join("RustRDP_Clip")
                    .join(format!("clip_{stamp}"));
                if let Err(err) = fs::create_dir_all(&stage_root) {
                    warn!(error = %err, "failed to create clipboard staging directory");
                    return;
                }

                let mut top_level_paths: Vec<PathBuf> = Vec::new();
                let mut queue: VecDeque<PendingDownloadFile> = VecDeque::new();

                for (idx, desc) in packed.files.iter().enumerate() {
                    let Some(rel) = sanitize_relative_path(&desc.name) else {
                        warn!(name = %desc.name, "ignoring unsafe remote clipboard path");
                        continue;
                    };
                    let dest = stage_root.join(&rel);

                    // Track top-level items (direct children of stage_root) for CF_HDROP
                    if let Some(first_comp) = rel.components().next() {
                        let top = stage_root.join(first_comp.as_os_str());
                        if !top_level_paths.contains(&top) {
                            top_level_paths.push(top);
                        }
                    }

                    let is_dir = desc
                        .attributes
                        .is_some_and(|a| a.contains(ClipboardFileAttributes::DIRECTORY));
                    if is_dir {
                        let _ = fs::create_dir_all(&dest);
                    } else {
                        if let Some(parent) = dest.parent() {
                            let _ = fs::create_dir_all(parent);
                        }
                        if desc.file_size == Some(0) {
                            let _ = File::create(&dest);
                        } else {
                            let _ = File::create(&dest);
                            queue.push_back(PendingDownloadFile {
                                index: idx as u32,
                                dest_path: dest,
                                expected_size: desc.file_size,
                                offset: 0,
                                need_size_query: desc.file_size.is_none(),
                            });
                        }
                    }
                }

                if let Ok(mut dl_slot) = self.state.remote_download.lock() {
                    *dl_slot = Some(RemoteDownloadState {
                        top_level_paths,
                        queue,
                        active: None,
                        next_stream_id: 0,
                    });
                }
                self.pump_next_remote_download();
            }
        }
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        let entry = self
            .state
            .local_files
            .lock()
            .ok()
            .and_then(|list| list.get(request.index as usize).cloned());

        let response = match entry {
            Some(entry) if !entry.is_dir => {
                if request.flags.contains(FileContentsFlags::SIZE) {
                    match fs::metadata(&entry.full_path) {
                        Ok(meta) => {
                            FileContentsResponse::new_size_response(request.stream_id, meta.len())
                        }
                        Err(err) => {
                            warn!(path = %entry.full_path.display(), error = %err, "failed to stat local clipboard file");
                            FileContentsResponse::new_error(request.stream_id)
                        }
                    }
                } else if request.flags.contains(FileContentsFlags::DATA) {
                    let to_read = (request.requested_size as usize).min(MAX_UPLOAD_CHUNK_SIZE);
                    let mut cached_guard = self.state.cached_upload_file.lock().ok();
                    let file_res = if let Some(ref mut slot) = cached_guard {
                        if slot.as_ref().is_none_or(|(idx, _)| *idx != request.index) {
                            match File::open(&entry.full_path) {
                                Ok(f) => **slot = Some((request.index, f)),
                                Err(err) => {
                                    warn!(path = %entry.full_path.display(), error = %err, "failed to open local clipboard file");
                                    **slot = None;
                                }
                            }
                        }
                        slot.as_mut().map(|(_, f)| {
                            f.seek(SeekFrom::Start(request.position))?;
                            let mut buf = vec![0u8; to_read];
                            let n = f.read(&mut buf)?;
                            buf.truncate(n);
                            Ok::<Vec<u8>, std::io::Error>(buf)
                        })
                    } else {
                        None
                    };

                    match file_res {
                        Some(Ok(buf)) => {
                            FileContentsResponse::new_data_response(request.stream_id, buf)
                        }
                        Some(Err(err)) => {
                            warn!(error = %err, "failed to read local clipboard file");
                            FileContentsResponse::new_error(request.stream_id)
                        }
                        None => FileContentsResponse::new_error(request.stream_id),
                    }
                } else {
                    FileContentsResponse::new_error(request.stream_id)
                }
            }
            _ => FileContentsResponse::new_error(request.stream_id),
        };

        let _ = self.tx.send(ClipAction::FileContentsResponse(response));
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        let owned = response.into_owned();
        {
            let mut guard = match self.state.remote_download.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            let Some(dl) = guard.as_mut() else {
                return;
            };
            let Some(active) = dl.active.as_mut() else {
                return;
            };

            if active.need_size_query {
                match owned.data_as_size() {
                    Ok(size) => {
                        active.expected_size = Some(size);
                        active.need_size_query = false;
                        if size == 0 {
                            dl.active = None;
                        }
                    }
                    Err(_) => {
                        warn!(path = %active.dest_path.display(), "remote FileContentsResponse SIZE returned error");
                        dl.active = None;
                    }
                }
            } else {
                let chunk = owned.data();
                if chunk.is_empty() {
                    dl.active = None;
                } else {
                    match OpenOptions::new().append(true).open(&active.dest_path) {
                        Ok(mut f) => {
                            if let Err(err) = f.write_all(chunk) {
                                warn!(error = %err, "failed writing staged remote file");
                                dl.active = None;
                            } else {
                                active.offset = active.offset.saturating_add(chunk.len() as u64);
                                if active
                                    .expected_size
                                    .is_some_and(|total| active.offset >= total)
                                {
                                    dl.active = None;
                                }
                            }
                        }
                        Err(err) => {
                            warn!(error = %err, "failed opening staged remote file");
                            dl.active = None;
                        }
                    }
                }
            }
        }
        self.pump_next_remote_download();
    }

    fn on_lock(&mut self, _data_id: LockDataId) {}
    fn on_unlock(&mut self, _data_id: LockDataId) {}
}

struct DirectCliprdrBackendFactory {
    tx: mpsc::UnboundedSender<ClipAction>,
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
        tx: mpsc::UnboundedSender<ClipAction>,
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

/// Encodes a `PackedFileList` and sets the Win32 `FD_PROGRESSUI` (`0x00004000`) flag on every
/// `FileDescriptor` so remote Windows Explorer displays the native file copy progress dialog.
pub fn encode_packed_file_list_with_progress(
    packed: &PackedFileList,
) -> ironrdp::core::EncodeResult<Vec<u8>> {
    let mut bytes = encode_vec(packed)?;
    for i in 0..packed.files.len() {
        let offset = 4 + i * FILE_DESCRIPTOR_WIRE_SIZE;
        if offset + 4 <= bytes.len() {
            let mut flags =
                u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap_or([0; 4]));
            flags |= FD_PROGRESSUI;
            bytes[offset..offset + 4].copy_from_slice(&flags.to_le_bytes());
        }
    }
    Ok(bytes)
}

/// Recursively collects local files/folders into MS-RDPECLIP relative entries.
fn collect_local_file_entries(roots: &[PathBuf]) -> Vec<LocalFileEntry> {
    let mut out = Vec::new();
    for root in roots {
        let Some(base_name) = root.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        collect_entry_recursive(root, base_name, &mut out);
    }
    out
}

fn collect_entry_recursive(path: &Path, rel_name: &str, out: &mut Vec<LocalFileEntry>) {
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    let is_dir = meta.is_dir();
    let size = if is_dir { 0 } else { meta.len() };
    let filetime = meta
        .modified()
        .ok()
        .map(system_time_to_filetime)
        .unwrap_or(0);

    out.push(LocalFileEntry {
        relative_name: rel_name.to_owned(),
        full_path: path.to_path_buf(),
        is_dir,
        size,
        filetime,
    });

    if is_dir {
        if let Ok(rd) = fs::read_dir(path) {
            for entry in rd.flatten() {
                let child_path = entry.path();
                if let Some(child_name) = child_path.file_name().and_then(|s| s.to_str()) {
                    let child_rel = format!("{rel_name}\\{child_name}");
                    collect_entry_recursive(&child_path, &child_rel, out);
                }
            }
        }
    }
}

fn system_time_to_filetime(t: SystemTime) -> u64 {
    const EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;
    let unix_100ns = t
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().saturating_mul(10_000_000) + u64::from(d.subsec_nanos() / 100))
        .unwrap_or(0);
    unix_100ns.saturating_add(EPOCH_DIFF_100NS)
}

/// Validates and converts a remote MS-RDPECLIP relative file path (using `\` or `/`)
/// into a safe relative `PathBuf`, rejecting path traversal (`..`) or absolute paths.
pub fn sanitize_relative_path(raw: &str) -> Option<PathBuf> {
    let normalized = raw.trim().replace('\\', "/");
    if normalized.is_empty() {
        return None;
    }
    let mut clean = PathBuf::new();
    for comp in Path::new(&normalized).components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if clean.as_os_str().is_empty() {
        None
    } else {
        Some(clean)
    }
}

/// Encodes a list of local paths into a Win32 `DROPFILES` (`CF_HDROP`) binary payload.
pub fn encode_dropfiles_wide(paths: &[PathBuf]) -> Vec<u8> {
    const DROPFILES_HEADER_SIZE: u32 = 20;
    let mut out = Vec::new();
    // DROPFILES struct: pFiles (u32), pt.x (i32), pt.y (i32), fNC (i32), fWide (i32 = 1)
    out.extend_from_slice(&DROPFILES_HEADER_SIZE.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&1i32.to_le_bytes());

    for path in paths {
        let s = path.to_string_lossy();
        for unit in s.encode_utf16() {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        out.extend_from_slice(&[0u8, 0u8]);
    }
    // Double-NUL terminator
    out.extend_from_slice(&[0u8, 0u8]);
    out
}

/// Decodes a Win32 `DROPFILES` (`CF_HDROP`) binary payload into a list of paths.
pub fn decode_dropfiles(bytes: &[u8]) -> Vec<PathBuf> {
    if bytes.len() < 20 {
        return Vec::new();
    }
    let offset = u32::from_le_bytes(bytes[0..4].try_into().unwrap_or([0; 4])) as usize;
    let f_wide = i32::from_le_bytes(bytes[16..20].try_into().unwrap_or([0; 4])) != 0;
    if offset >= bytes.len() {
        return Vec::new();
    }
    let payload = &bytes[offset..];
    let mut paths = Vec::new();

    if f_wide {
        let mut units = Vec::new();
        for chunk in payload.chunks_exact(2) {
            let u = u16::from_le_bytes([chunk[0], chunk[1]]);
            if u == 0 {
                if units.is_empty() {
                    break; // Double-NUL terminator
                }
                let s = String::from_utf16_lossy(&units);
                paths.push(PathBuf::from(s));
                units.clear();
            } else {
                units.push(u);
            }
        }
    } else {
        for part in payload.split(|&b| b == 0) {
            if part.is_empty() {
                break;
            }
            paths.push(PathBuf::from(String::from_utf8_lossy(part).into_owned()));
        }
    }

    paths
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
fn read_clipboard_memory<T>(format: u32, read: impl FnOnce(&[u8]) -> Option<T>) -> Option<T> {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    // SAFETY: Only used for HGLOBAL formats. The borrowed bytes stay locked
    // until the callback has finished reading them.
    unsafe {
        if format == 0 || IsClipboardFormatAvailable(format) == 0 {
            return None;
        }
        if !open_clipboard_with_retry() {
            return None;
        }
        let result = (|| {
            let handle = GetClipboardData(format);
            if handle.is_null() {
                return None;
            }
            let size = GlobalSize(handle);
            if size == 0 || size > isize::MAX as usize {
                return None;
            }
            let ptr = GlobalLock(handle) as *const u8;
            if ptr.is_null() {
                return None;
            }
            let slice = std::slice::from_raw_parts(ptr, size);
            let result = read(slice);
            GlobalUnlock(handle);
            result
        })();
        CloseClipboard();
        result
    }
}

#[cfg(windows)]
fn read_os_clipboard_dib() -> Option<Vec<u8>> {
    // Windows can synthesize CF_DIB from CF_BITMAP and CF_DIBV5.
    let id = ClipboardFormatId::CF_DIB;
    if let Some(dib) = read_clipboard_memory(id.value(), |bytes| {
        valid_screenshot_dib(id, bytes).then(|| bytes.to_vec())
    }) {
        return Some(dib);
    }
    use windows_sys::Win32::System::DataExchange::RegisterClipboardFormatW;
    // SAFETY: The format name is a static NUL-terminated wide string.
    let png = unsafe { RegisterClipboardFormatW(windows_sys::w!("PNG")) };
    let bytes = read_clipboard_memory(png, |bytes| {
        (bytes.len() <= MAX_IMAGE_BYTES).then(|| bytes.to_vec())
    })?;
    png_to_dib(&bytes)
}

#[cfg(not(windows))]
fn read_os_clipboard_dib() -> Option<Vec<u8>> {
    None
}

#[cfg(windows)]
fn read_os_clipboard_hdrop() -> Option<Vec<PathBuf>> {
    const CF_HDROP: u32 = 15;
    read_clipboard_memory(CF_HDROP, |bytes| {
        let paths = decode_dropfiles(bytes);
        (!paths.is_empty()).then_some(paths)
    })
}

#[cfg(not(windows))]
fn read_os_clipboard_hdrop() -> Option<Vec<PathBuf>> {
    None
}

#[cfg(windows)]
fn write_os_clipboard_hdrop(paths: &[PathBuf]) -> bool {
    let payload = encode_dropfiles_wide(paths);
    let drop_format = ClipboardFormatId::CF_HDROP.value();
    if let Some(dib) = staged_png_dib(paths) {
        return write_os_clipboard_formats(&[
            (ClipboardFormatId::CF_DIB.value(), &dib),
            (drop_format, &payload),
        ]);
    }
    write_os_clipboard_raw(drop_format, &payload)
}

#[cfg(not(windows))]
fn write_os_clipboard_hdrop(_paths: &[PathBuf]) -> bool {
    false
}

#[cfg(windows)]
fn read_os_clipboard_utf16_nul() -> Option<Vec<u8>> {
    read_clipboard_memory(ClipboardFormatId::CF_UNICODETEXT.value(), |bytes| {
        if bytes.len() < 2 {
            return None;
        }
        let end = bytes
            .chunks_exact(2)
            .position(|pair| pair == [0, 0])
            .map_or(bytes.len() & !1, |index| (index + 1) * 2);
        Some(ensure_utf16_nul(&bytes[..end]))
    })
}

#[cfg(not(windows))]
fn read_os_clipboard_utf16_nul() -> Option<Vec<u8>> {
    None
}

#[cfg(windows)]
fn write_os_clipboard_utf16_nul(utf16_nul: &[u8]) -> bool {
    if utf16_nul.len() < 2 {
        return false;
    }
    write_os_clipboard_raw(13, utf16_nul) // CF_UNICODETEXT = 13
}

#[cfg(not(windows))]
fn write_os_clipboard_utf16_nul(_utf16_nul: &[u8]) -> bool {
    false
}

#[cfg(not(windows))]
fn write_os_clipboard_raw(_format: u32, _data: &[u8]) -> bool {
    false
}

#[cfg(windows)]
fn native_screenshot_bitmap(data: &[u8]) -> windows_sys::Win32::Graphics::Gdi::HBITMAP {
    use windows_sys::Win32::Graphics::Gdi::{
        CreateDIBitmap, GetDC, ReleaseDC, BITMAPINFO, CBM_INIT, DIB_RGB_COLORS,
    };
    // Only hand GDI a fixed-size RGB header and rows whose bounds we checked.
    if !valid_screenshot_dib(ClipboardFormatId::CF_DIB, data)
        || data[0] != 40
        || data[14] != 24
        || data[16] != 0
        || data[32..36] != [0; 4]
    {
        return std::ptr::null_mut();
    }
    // SAFETY: BITMAPINFO is a plain C structure. CreateDIBitmap copies the
    // padded rows synchronously and the caller owns the resulting HBITMAP.
    unsafe {
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader.biSize = 40;
        info.bmiHeader.biWidth = i32::from_le_bytes(data[4..8].try_into().unwrap());
        info.bmiHeader.biHeight = i32::from_le_bytes(data[8..12].try_into().unwrap());
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 24;
        let dc = GetDC(std::ptr::null_mut());
        if dc.is_null() {
            return std::ptr::null_mut();
        }
        let bitmap = CreateDIBitmap(
            dc,
            &info.bmiHeader,
            CBM_INIT as u32,
            data[40..].as_ptr().cast(),
            &info,
            DIB_RGB_COLORS,
        );
        ReleaseDC(std::ptr::null_mut(), dc);
        bitmap
    }
}

#[cfg(windows)]
fn write_os_clipboard_raw(format: u32, data: &[u8]) -> bool {
    write_os_clipboard_formats(&[(format, data)])
}

#[cfg(windows)]
fn write_os_clipboard_formats(formats: &[(u32, &[u8])]) -> bool {
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
    };

    if formats.is_empty() || formats.iter().any(|(_, data)| data.is_empty()) {
        return false;
    }

    // SAFETY: Standard Win32 clipboard write; on SetClipboardData success Windows owns `hmem`.
    unsafe {
        if !open_clipboard_with_retry() {
            warn!("could not open Windows clipboard to write remote data");
            return false;
        }
        // Empty only once so the file and bitmap share a single clipboard update.
        if EmptyClipboard() == 0 {
            CloseClipboard();
            return false;
        }
        let mut ok = false;
        for &(format, data) in formats {
            let hmem = GlobalAlloc(GMEM_MOVEABLE, data.len());
            if hmem.is_null() {
                continue;
            }
            let dst = GlobalLock(hmem) as *mut u8;
            if dst.is_null() {
                GlobalFree(hmem);
                continue;
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
            GlobalUnlock(hmem);
            if SetClipboardData(format, hmem).is_null() {
                GlobalFree(hmem);
                warn!(format, "failed to publish Windows clipboard format");
                continue;
            }
            ok = true;
            // Offer a real CF_BITMAP as well for native Windows paste targets.
            if format == ClipboardFormatId::CF_DIB.value() {
                let bitmap = native_screenshot_bitmap(data);
                if !bitmap.is_null()
                    && SetClipboardData(ClipboardFormatId::CF_BITMAP.value(), bitmap).is_null()
                {
                    windows_sys::Win32::Graphics::Gdi::DeleteObject(bitmap);
                }
            }
        }
        CloseClipboard();
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opaque_screenshot_preserves_bgr_and_pads_each_row() {
        let mut dib = vec![0u8; 56];
        dib[0] = 40;
        dib[4] = 2;
        dib[8] = 2;
        dib[12] = 1;
        dib[14] = 32;
        dib[40..].copy_from_slice(&[255, 0, 0, 0, 0, 255, 0, 0, 0, 0, 255, 0, 255, 255, 255, 0]);
        let id = ClipboardFormatId::CF_DIB;
        let rgb = opaque_screenshot_dib(id, &dib).unwrap();
        assert!(valid_screenshot_dib(id, &rgb));
        assert_eq!(rgb[14], 24);
        assert_eq!(
            &rgb[40..],
            &[255, 0, 0, 0, 255, 0, 0, 0, 0, 0, 255, 255, 255, 255, 0, 0]
        );
        assert!(opaque_screenshot_dib(id, &dib[..55]).is_none());
        assert!(opaque_screenshot_dib(id, &rgb).is_none());
    }

    #[test]
    fn serves_only_the_advertised_local_bitmap() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let state = Arc::new(ClipboardSharedState::new());
        let mut backend = DirectCliprdrBackend {
            tx,
            state: state.clone(),
        };
        let format = ClipboardFormatId::CF_DIB;
        let mut dib = vec![0; 44];
        dib[0] = 40;
        dib[4] = 1;
        dib[8] = 1;
        dib[12] = 1;
        dib[14] = 32;
        dib[40] = 255;
        assert!(valid_screenshot_dib(format, &dib));
        assert_eq!(state.cache_local_dib(dib.clone())[0].id(), format);
        for _ in 0..2 {
            backend.on_format_data_request(FormatDataRequest { format });
            assert!(matches!(rx.try_recv(), Ok(ClipAction::FormatData(r)) if r.data() == dib));
        }
        state.local_dib.lock().unwrap().take();
        backend.on_format_data_request(FormatDataRequest { format });
        assert!(matches!(rx.try_recv(), Ok(ClipAction::FormatData(r)) if r.is_error()));
    }

    #[test]
    fn requests_remote_screenshots_and_discards_superseded_responses() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let state = Arc::new(ClipboardSharedState::new());
        let mut backend = DirectCliprdrBackend {
            tx,
            state: state.clone(),
        };
        let png = ClipboardFormatId::new(0xc123);
        let formats = [
            ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT),
            ClipboardFormat::new(png).with_name(ClipboardFormatName::new("PNG")),
            ClipboardFormat::new(ClipboardFormatId::CF_DIBV5),
            ClipboardFormat::new(ClipboardFormatId::CF_DIB),
        ];
        for (i, format) in formats.iter().enumerate() {
            backend.on_remote_copy(&formats[..=i]);
            assert!(
                matches!(rx.try_recv(), Ok(ClipAction::InitiatePaste(id)) if id == format.id())
            );
        }
        backend.on_format_data_response(FormatDataResponse::new_error());
        assert_eq!(
            state.pending_paste.lock().unwrap().front(),
            Some(&PendingPasteKind::Png)
        );
        for _ in 0..3 {
            backend.on_format_data_response(FormatDataResponse::new_data(vec![0; 4]));
        }
        assert!(state.pending_paste.lock().unwrap().is_empty());
    }

    #[test]
    fn png_screenshot_becomes_padded_bottom_up_bgr() {
        use image::ImageEncoder;
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(
                &[255, 0, 0, 0, 0, 255],
                1,
                2,
                image::ExtendedColorType::Rgb8,
            )
            .unwrap();
        let dib = png_to_dib(&png).unwrap();
        assert!(valid_screenshot_dib(ClipboardFormatId::CF_DIB, &dib));
        assert_eq!(dib[14], 24);
        assert_eq!(&dib[40..], &[255, 0, 0, 0, 0, 0, 255, 0]);
        assert!(png_to_dib(&png[..8]).is_none());
    }

    #[test]
    fn prefers_pixels_to_a_virtual_screenshot_file() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (factory, _) = NativeClipboardHost::new().attach_session(tx);
        let mut backend = factory.build_cliprdr_backend();
        let formats = [
            file_group_descriptor_format(),
            ClipboardFormat::new(ClipboardFormatId::CF_DIB),
        ];
        backend.on_remote_copy(&formats);
        assert!(matches!(
            rx.try_recv(),
            Ok(ClipAction::InitiatePaste(ClipboardFormatId::CF_DIB))
        ));
        backend.on_remote_copy(&formats[..1]);
        assert!(
            matches!(rx.try_recv(), Ok(ClipAction::InitiatePaste(id)) if id == formats[0].id())
        );
    }

    #[test]
    fn only_single_valid_png_drops_offer_a_bitmap() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("rustrdp-{stamp}.PNG"));
        let paths = std::slice::from_ref(&path);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        use image::ImageEncoder;
        image::codecs::png::PngEncoder::new(&mut file)
            .write_image(
                &[255, 0, 0, 0, 0, 255],
                2,
                1,
                image::ExtendedColorType::Rgb8,
            )
            .unwrap();
        drop(file);
        let dib = staged_png_dib(paths).unwrap();
        assert_eq!(&dib[40..], &[0, 0, 255, 255, 0, 0, 0, 0]);
        assert!(staged_png_dib(&[path.clone(), path.clone()]).is_none());
        fs::write(&path, b"invalid PNG").unwrap();
        assert!(staged_png_dib(paths).is_none());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn checks_dib_headers_and_padded_top_down_rows() {
        let mut dib = vec![0u8; 132];
        dib[..4].copy_from_slice(&124u32.to_le_bytes());
        dib[4..8].copy_from_slice(&1i32.to_le_bytes());
        dib[8..12].copy_from_slice(&(-2i32).to_le_bytes());
        dib[12] = 1;
        dib[14] = 24;
        let format = ClipboardFormatId::CF_DIBV5;
        assert!(valid_screenshot_dib(format, &dib));
        assert!(!valid_screenshot_dib(format, &dib[..131]));
        dib[4..8].copy_from_slice(&i32::MAX.to_le_bytes());
        assert!(!valid_screenshot_dib(format, &dib));
    }

    #[test]
    fn round_trips_utf16_nul_clipboard_text() {
        let encoded = encode_utf16_nul("Hello RustRDP — سلام");
        assert!(encoded.ends_with(&[0, 0]));
        assert_eq!(decode_utf16_nul(&encoded), "Hello RustRDP — سلام");
    }

    #[test]
    fn round_trips_dropfiles_hdrop_payload() {
        let input = vec![
            PathBuf::from(r"C:\Temp\report.pdf"),
            PathBuf::from(r"C:\Temp\Folder\notes.txt"),
        ];
        let encoded = encode_dropfiles_wide(&input);
        let decoded = decode_dropfiles(&encoded);
        assert_eq!(decoded, input);
    }

    #[test]
    fn rejects_unsafe_remote_clipboard_paths() {
        assert_eq!(
            sanitize_relative_path(r"Folder\sub\file.txt"),
            Some(PathBuf::from("Folder/sub/file.txt"))
        );
        assert_eq!(sanitize_relative_path(r"..\escape.exe"), None);
        assert_eq!(sanitize_relative_path(r"C:\Windows\evil.dll"), None);
        assert_eq!(sanitize_relative_path("/etc/passwd"), None);
    }

    #[test]
    fn sets_fd_progressui_flag_on_encoded_file_list() {
        let packed = PackedFileList {
            files: vec![FileDescriptor {
                attributes: Some(ClipboardFileAttributes::ARCHIVE),
                last_write_time: Some(12345),
                file_size: Some(4096),
                name: "sample.bin".to_owned(),
            }],
        };
        let bytes = encode_packed_file_list_with_progress(&packed).expect("encode");
        let flags = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        assert_ne!(flags & FD_PROGRESSUI, 0, "FD_PROGRESSUI must be set");
    }
}
