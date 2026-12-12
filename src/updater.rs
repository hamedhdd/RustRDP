use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use sha2::{Digest, Sha256};

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const GITHUB_REPO_OWNER: &str = "hamedhdd";
pub const GITHUB_REPO_NAME: &str = "RustRDP";
const LATEST_RELEASE_URL: &str = "https://api.github.com/repos/hamedhdd/RustRDP/releases/latest";

const MAX_RELEASE_JSON_BYTES: usize = 1024 * 1024; // 1 MiB
const MAX_CHECKSUM_BYTES: usize = 16 * 1024; // 16 KiB
const MAX_UPDATE_BINARY_BYTES: u64 = 128 * 1024 * 1024; // 128 MiB
const MAX_REDIRECTS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SemVer {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl SemVer {
    /// Parses `vX.Y.Z` or `X.Y.Z` (ignoring optional `-prerelease` / `+build` metadata).
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let without_v = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        let core = without_v
            .split(&['-', '+'][..])
            .next()
            .unwrap_or(without_v);
        let mut parts = core.split('.');
        let major = parts.next()?.parse::<u32>().ok()?;
        let minor = parts.next()?.parse::<u32>().ok()?;
        let patch = parts.next()?.parse::<u32>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor,
            patch,
        })
    }
}

impl std::fmt::Display for SemVer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: SemVer,
    pub tag_name: String,
    pub title: String,
    pub release_notes: String,
    pub html_url: String,
    pub asset_name: String,
    pub download_url: String,
    pub asset_size: u64,
    pub checksum_asset_url: Option<String>,
    pub expected_sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    UpToDate { current: SemVer, latest: SemVer },
    UpdateAvailable(ReleaseInfo),
}

#[derive(Debug, Clone)]
pub enum UpdateProgress {
    Downloading {
        downloaded: u64,
        total: Option<u64>,
    },
    Verifying,
    Installing,
    ReadyToRestart {
        new_version: String,
    },
    Failed(String),
}

#[derive(Debug, Deserialize)]
struct GitHubReleaseApi {
    tag_name: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    assets: Vec<GitHubAssetApi>,
}

#[derive(Debug, Deserialize)]
struct GitHubAssetApi {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

fn is_allowed_github_host(host: &str) -> bool {
    if matches!(
        host,
        "api.github.com"
            | "github.com"
            | "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
            | "github-releases.githubusercontent.com"
    ) {
        return true;
    }
    if let Some(sub) = host.strip_suffix(".githubusercontent.com") {
        return !sub.is_empty()
            && !sub.starts_with('.')
            && !sub.ends_with('.')
            && sub
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.');
    }
    false
}

/// Validates that `url` is strictly HTTPS on port 443 targeting an allow-listed GitHub host.
/// Returns `(host, port, path_and_query)` for safe WinHTTP connection.
pub fn is_allowed_https_url(url: &str) -> Result<(String, u16, String), String> {
    let trimmed = url.trim();
    if trimmed.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        return Err("Update URL contains invalid control or whitespace characters.".to_owned());
    }
    let Some(rest) = trimmed.strip_prefix("https://") else {
        return Err("Only HTTPS update URLs are allowed.".to_owned());
    };
    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err("Invalid authority in update URL.".to_owned());
    }
    let (host_raw, port) = if let Some((h, p)) = authority.rsplit_once(':') {
        let parsed = p
            .parse::<u16>()
            .map_err(|_| "Invalid port in update URL.".to_owned())?;
        if parsed != 443 {
            return Err("Only standard HTTPS port 443 is permitted for updates.".to_owned());
        }
        (h, parsed)
    } else {
        (authority, 443)
    };

    let host = host_raw.to_ascii_lowercase();
    if !is_allowed_github_host(&host) {
        return Err(format!(
            "Refused untrusted update download host: {host}"
        ));
    }

    Ok((host, port, path_and_query.to_owned()))
}

fn find_hex64_token(line: &str) -> Option<String> {
    for raw_tok in line.split(|c: char| !c.is_ascii_alphanumeric()) {
        if raw_tok.len() == 64 && raw_tok.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(raw_tok.to_ascii_uppercase());
        }
    }
    None
}

/// Extracts a 64-character SHA-256 hex digest from a `.sha256` file or GitHub Release markdown notes.
pub fn extract_sha256_from_text(text: &str) -> Option<String> {
    // Pass 1: prefer lines explicitly referencing SHA-256 / SHA256 / RustRDP.exe
    for line in text.lines() {
        let upper = line.to_ascii_uppercase();
        if upper.contains("SHA-256") || upper.contains("SHA256") || upper.contains("RUSTRDP.EXE") {
            if let Some(hex) = find_hex64_token(line) {
                return Some(hex);
            }
        }
    }
    // Pass 2: accept a bare 64-hex token anywhere (standard `.sha256` checksum file)
    for line in text.lines() {
        if let Some(hex) = find_hex64_token(line) {
            return Some(hex);
        }
    }
    None
}

/// Compares two hex strings in constant time (case-insensitive for ASCII hex).
pub fn constant_time_hex_eq(a: &str, b: &str) -> bool {
    let ab = a.trim().as_bytes();
    let bb = b.trim().as_bytes();
    if ab.len() != bb.len() || ab.is_empty() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x.to_ascii_uppercase() ^ y.to_ascii_uppercase();
    }
    diff == 0
}

/// Verifies basic Windows PE header integrity (`MZ` + `e_lfanew` -> `PE\0\0`).
pub fn verify_windows_pe_header(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() < 64 {
        return Err("Downloaded file is too small to be a valid Windows executable.".to_owned());
    }
    if &bytes[0..2] != b"MZ" {
        return Err("Downloaded file does not have a valid Windows MZ header.".to_owned());
    }
    let lfanew = u32::from_le_bytes([bytes[60], bytes[61], bytes[62], bytes[63]]) as usize;
    let end = lfanew
        .checked_add(4)
        .ok_or_else(|| "Invalid PE header offset in downloaded executable.".to_owned())?;
    if end > bytes.len() || &bytes[lfanew..end] != b"PE\0\0" {
        return Err("Downloaded file does not contain a valid PE signature.".to_owned());
    }
    Ok(())
}

/// Parses GitHub `/releases/latest` JSON against `current` version.
pub fn parse_github_release_json(json: &str, current: SemVer) -> Result<UpdateCheckOutcome, String> {
    let api: GitHubReleaseApi = serde_json::from_str(json)
        .map_err(|e| format!("Failed to parse GitHub release metadata: {e}"))?;

    if api.draft || api.prerelease {
        return Err("Latest GitHub release is marked draft or prerelease.".to_owned());
    }

    let latest = SemVer::parse(&api.tag_name)
        .ok_or_else(|| format!("Unrecognized release version tag: {}", api.tag_name))?;

    if latest <= current {
        return Ok(UpdateCheckOutcome::UpToDate { current, latest });
    }

    let exe_asset = api
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("RustRDP.exe"))
        .ok_or_else(|| {
            format!(
                "Release {} does not contain a RustRDP.exe download asset.",
                api.tag_name
            )
        })?;

    if exe_asset.size > MAX_UPDATE_BINARY_BYTES {
        return Err(format!(
            "Release asset {} exceeds maximum allowed update size ({} MB).",
            exe_asset.name,
            MAX_UPDATE_BINARY_BYTES / (1024 * 1024)
        ));
    }

    is_allowed_https_url(&exe_asset.browser_download_url)?;

    let checksum_asset_url = api
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("RustRDP.exe.sha256"))
        .map(|a| a.browser_download_url.clone());

    if let Some(ref c_url) = checksum_asset_url {
        is_allowed_https_url(c_url)?;
    }

    let html_url = if is_allowed_https_url(&api.html_url).is_ok() {
        api.html_url
    } else {
        format!(
            "https://github.com/{GITHUB_REPO_OWNER}/{GITHUB_REPO_NAME}/releases/tag/{}",
            api.tag_name
        )
    };

    let title = if api.name.trim().is_empty() {
        format!("RustRDP {}", api.tag_name)
    } else {
        api.name
    };

    let expected_sha256 = extract_sha256_from_text(&api.body);

    Ok(UpdateCheckOutcome::UpdateAvailable(ReleaseInfo {
        version: latest,
        tag_name: api.tag_name,
        title,
        release_notes: api.body,
        html_url,
        asset_name: exe_asset.name.clone(),
        download_url: exe_asset.browser_download_url.clone(),
        asset_size: exe_asset.size,
        checksum_asset_url,
        expected_sha256,
    }))
}

#[cfg(windows)]
mod winhttp_client {
    use std::ffi::c_void;

    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Networking::WinHttp::{
        WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
        WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption,
        WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE,
        WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2, WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3,
        WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_NEVER,
        WINHTTP_OPTION_SECURE_PROTOCOLS, WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER,
        WINHTTP_QUERY_LOCATION, WINHTTP_QUERY_STATUS_CODE,
    };

    use super::*;

    struct HInternet(*mut c_void);

    impl Drop for HInternet {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was returned by a WinHTTP handle creation API.
                unsafe {
                    WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    fn to_wide_nul(s: &str) -> Vec<u16> {
        let mut w: Vec<u16> = s.encode_utf16().collect();
        w.push(0);
        w
    }

    fn query_header_wide(request: *mut c_void, info_level: u32) -> Option<String> {
        let mut buf = [0u16; 2048];
        let mut byte_len = (buf.len() * std::mem::size_of::<u16>()) as u32;
        // SAFETY: `buf` is stack-allocated and `byte_len` passes its exact byte capacity.
        let ok = unsafe {
            WinHttpQueryHeaders(
                request,
                info_level,
                std::ptr::null(),
                buf.as_mut_ptr().cast(),
                &mut byte_len,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return None;
        }
        let unit_len = (byte_len as usize) / std::mem::size_of::<u16>();
        let clamped = unit_len.min(buf.len());
        Some(String::from_utf16_lossy(&buf[..clamped]))
    }

    fn open_session() -> Result<HInternet, String> {
        let ua = to_wide_nul(&format!("RustRDP/{CURRENT_VERSION}"));
        // SAFETY: Valid NUL-terminated User-Agent with OS automatic proxy settings.
        let raw = unsafe {
            WinHttpOpen(
                ua.as_ptr(),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                std::ptr::null(),
                std::ptr::null(),
                0,
            )
        };
        if raw.is_null() {
            // SAFETY: Read error code immediately after failed `WinHttpOpen`.
            let err = unsafe { GetLastError() };
            return Err(format!("WinHTTP initialization failed (error {err})."));
        }
        let session = HInternet(raw);

        // SAFETY: Set reasonable network timeouts (resolve 10s, connect 10s, send 15s, receive 60s).
        unsafe {
            WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, 60_000);
        }

        // Enforce TLS 1.2 / 1.3 only (disable SSLv3 / TLS 1.0 / TLS 1.1).
        let tls_12_13 = WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2 | WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3;
        // SAFETY: `tls_12_13` is a 4-byte `u32` passed for `WINHTTP_OPTION_SECURE_PROTOCOLS`.
        let proto_ok = unsafe {
            WinHttpSetOption(
                session.0,
                WINHTTP_OPTION_SECURE_PROTOCOLS,
                (&tls_12_13 as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            )
        };
        if proto_ok == 0 {
            let tls_12_only = WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2;
            // SAFETY: Fallback when local Schannel does not expose TLS 1.3 flag.
            unsafe {
                WinHttpSetOption(
                    session.0,
                    WINHTTP_OPTION_SECURE_PROTOCOLS,
                    (&tls_12_only as *const u32).cast(),
                    std::mem::size_of::<u32>() as u32,
                );
            }
        }

        Ok(session)
    }

    fn resolve_redirect_url(current_host: &str, location: &str) -> Result<String, String> {
        let loc = location.trim();
        let resolved = if loc.starts_with('/') {
            format!("https://{current_host}{loc}")
        } else {
            loc.to_owned()
        };
        is_allowed_https_url(&resolved)?;
        Ok(resolved)
    }

    fn open_allowed_request<'a>(
        session: &HInternet,
        initial_url: &str,
        accept: &str,
    ) -> Result<(HInternet, HInternet, Option<u64>), String> {
        let mut current_url = initial_url.to_owned();
        let verb = to_wide_nul("GET");
        let headers = to_wide_nul(&format!(
            "Accept: {accept}\r\nX-GitHub-Api-Version: 2022-11-28\r\n"
        ));

        for _hop in 0..=MAX_REDIRECTS {
            let (host, port, path) = is_allowed_https_url(&current_url)?;
            let host_w = to_wide_nul(&host);
            let path_w = to_wide_nul(&path);

            // SAFETY: Connects strictly to allow-listed HTTPS host on port 443.
            let conn_raw = unsafe { WinHttpConnect(session.0, host_w.as_ptr(), port, 0) };
            if conn_raw.is_null() {
                let err = unsafe { GetLastError() };
                return Err(format!("Failed to connect to {host} (WinHTTP error {err})."));
            }
            let conn = HInternet(conn_raw);

            // SAFETY: Opens TLS-enforced (`WINHTTP_FLAG_SECURE`) GET request.
            let req_raw = unsafe {
                WinHttpOpenRequest(
                    conn.0,
                    verb.as_ptr(),
                    path_w.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    WINHTTP_FLAG_SECURE,
                )
            };
            if req_raw.is_null() {
                let err = unsafe { GetLastError() };
                return Err(format!("Failed to open HTTPS request to {host} (error {err})."));
            }
            let req = HInternet(req_raw);

            // Disable automatic redirects so every Location header is checked against `is_allowed_https_url`.
            let no_redir = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
            // SAFETY: `no_redir` is a valid 4-byte `u32` option value.
            unsafe {
                WinHttpSetOption(
                    req.0,
                    WINHTTP_OPTION_REDIRECT_POLICY,
                    (&no_redir as *const u32).cast(),
                    std::mem::size_of::<u32>() as u32,
                );
            }

            // SAFETY: `headers` is NUL-terminated; `-1` uses full length cleanly.
            let send_ok = unsafe {
                WinHttpSendRequest(
                    req.0,
                    headers.as_ptr(),
                    u32::MAX,
                    std::ptr::null(),
                    0,
                    0,
                    0,
                )
            };
            if send_ok == 0 {
                let err = unsafe { GetLastError() };
                return Err(format!("HTTPS request to {host} failed (error {err})."));
            }

            // SAFETY: Wait for response headers over the active WinHTTP request.
            if unsafe { WinHttpReceiveResponse(req.0, std::ptr::null_mut()) } == 0 {
                let err = unsafe { GetLastError() };
                return Err(format!("Failed receiving response from {host} (error {err})."));
            }

            let mut status: u32 = 0;
            let mut status_size = std::mem::size_of::<u32>() as u32;
            // SAFETY: Reads HTTP numeric status code into `status`.
            let st_ok = unsafe {
                WinHttpQueryHeaders(
                    req.0,
                    WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                    std::ptr::null(),
                    (&mut status as *mut u32).cast(),
                    &mut status_size,
                    std::ptr::null_mut(),
                )
            };
            if st_ok == 0 {
                let err = unsafe { GetLastError() };
                return Err(format!("Failed reading HTTP status from {host} (error {err})."));
            }

            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                let Some(loc) = query_header_wide(req.0, WINHTTP_QUERY_LOCATION) else {
                    return Err(format!("Redirect HTTP {status} missing Location header."));
                };
                current_url = resolve_redirect_url(&host, &loc)?;
                continue;
            }

            if status != 200 {
                return Err(match status {
                    403 => "GitHub API returned HTTP 403 (rate limit or access denied).".to_owned(),
                    404 => "GitHub release or asset was not found (HTTP 404).".to_owned(),
                    _ => format!("GitHub server returned HTTP {status}."),
                });
            }

            let content_len = query_header_wide(req.0, WINHTTP_QUERY_CONTENT_LENGTH)
                .and_then(|s| s.trim().parse::<u64>().ok());
            return Ok((conn, req, content_len));
        }

        Err("Too many redirects while contacting GitHub.".to_owned())
    }

    pub fn http_get_bytes(url: &str, accept: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        let session = open_session()?;
        let (_conn, req, content_len) = open_allowed_request(&session, url, accept)?;
        if let Some(len) = content_len {
            if len > max_bytes as u64 {
                return Err(format!(
                    "Response size ({len} bytes) exceeds limit ({max_bytes} bytes)."
                ));
            }
        }

        let mut out = Vec::with_capacity(content_len.unwrap_or(8192).min(max_bytes as u64) as usize);
        let mut chunk = [0u8; 16 * 1024];
        loop {
            let mut bytes_read: u32 = 0;
            // SAFETY: `chunk` is valid for `chunk.len()` bytes.
            let ok = unsafe {
                WinHttpReadData(
                    req.0,
                    chunk.as_mut_ptr().cast(),
                    chunk.len() as u32,
                    &mut bytes_read,
                )
            };
            if ok == 0 {
                let err = unsafe { GetLastError() };
                return Err(format!("Network read error during update check (error {err})."));
            }
            if bytes_read == 0 {
                break;
            }
            let n = bytes_read as usize;
            if out.len().saturating_add(n) > max_bytes {
                return Err(format!("Response exceeded {max_bytes}-byte safety cap."));
            }
            out.extend_from_slice(&chunk[..n]);
        }
        Ok(out)
    }

    pub fn http_download_to_file(
        url: &str,
        dest: &Path,
        max_bytes: u64,
        on_progress: &mut dyn FnMut(u64, Option<u64>),
    ) -> Result<(u64, String), String> {
        let session = open_session()?;
        let (_conn, req, content_len) =
            open_allowed_request(&session, url, "application/octet-stream")?;
        if let Some(len) = content_len {
            if len > max_bytes {
                return Err(format!(
                    "Download size ({len} bytes) exceeds {max_bytes}-byte safety cap."
                ));
            }
        }

        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dest)
            .map_err(|e| format!("Failed creating temporary update file: {e}"))?;

        let mut hasher = Sha256::new();
        let mut total_written: u64 = 0;
        let mut chunk = vec![0u8; 64 * 1024];
        on_progress(0, content_len);

        loop {
            let mut bytes_read: u32 = 0;
            // SAFETY: `chunk` is a heap buffer of `chunk.len()` bytes.
            let ok = unsafe {
                WinHttpReadData(
                    req.0,
                    chunk.as_mut_ptr().cast(),
                    chunk.len() as u32,
                    &mut bytes_read,
                )
            };
            if ok == 0 {
                let err = unsafe { GetLastError() };
                return Err(format!("Update download interrupted (WinHTTP error {err})."));
            }
            if bytes_read == 0 {
                break;
            }
            let n = bytes_read as usize;
            let next_total = total_written.saturating_add(n as u64);
            if next_total > max_bytes {
                return Err(format!(
                    "Update download exceeded {max_bytes}-byte safety cap."
                ));
            }
            file.write_all(&chunk[..n])
                .map_err(|e| format!("Failed writing update file: {e}"))?;
            hasher.update(&chunk[..n]);
            total_written = next_total;
            on_progress(total_written, content_len);
        }

        file.flush()
            .map_err(|e| format!("Failed flushing update file: {e}"))?;
        drop(file);

        let digest = hasher.finalize();
        let hex: String = digest.iter().map(|b| format!("{b:02X}")).collect();
        Ok((total_written, hex))
    }
}

#[cfg(not(windows))]
mod winhttp_client {
    use super::*;

    pub fn http_get_bytes(_url: &str, _accept: &str, _max_bytes: usize) -> Result<Vec<u8>, String> {
        Err("Built-in GitHub auto-update is supported on Windows.".to_owned())
    }

    pub fn http_download_to_file(
        _url: &str,
        _dest: &Path,
        _max_bytes: u64,
        _on_progress: &mut dyn FnMut(u64, Option<u64>),
    ) -> Result<(u64, String), String> {
        Err("Built-in GitHub auto-update is supported on Windows.".to_owned())
    }
}

/// Queries GitHub `/releases/latest` over TLS and compares against `CURRENT_VERSION`.
pub fn check_for_updates() -> Result<UpdateCheckOutcome, String> {
    let current = SemVer::parse(CURRENT_VERSION)
        .ok_or_else(|| format!("Invalid embedded version: {CURRENT_VERSION}"))?;
    let bytes = winhttp_client::http_get_bytes(
        LATEST_RELEASE_URL,
        "application/vnd.github+json",
        MAX_RELEASE_JSON_BYTES,
    )?;
    let json = String::from_utf8(bytes)
        .map_err(|_| "GitHub release response is not valid UTF-8.".to_owned())?;
    parse_github_release_json(&json, current)
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Replaces `live_exe` with already-verified `staged_exe` using atomic same-directory renames
/// and rolls back `old_exe` if putting `staged_exe` in place fails.
fn swap_executable_atomically(live_exe: &Path, staged_exe: &Path) -> Result<(), String> {
    let old_exe = append_suffix(live_exe, ".old");
    if old_exe.exists() {
        let _ = fs::remove_file(&old_exe);
    }

    fs::rename(live_exe, &old_exe).map_err(|e| {
        format!(
            "Cannot replace RustRDP.exe in place ({e}). Check folder write permissions."
        )
    })?;

    if let Err(err) = fs::rename(staged_exe, live_exe) {
        let _ = fs::rename(&old_exe, live_exe);
        return Err(format!("Failed moving verified update into place: {err}"));
    }

    Ok(())
}

/// Downloads the release binary to a unique temporary file alongside `current_exe`,
/// verifies SHA-256 checksum + Windows PE header (failing closed if missing or invalid),
/// and performs an atomic NTFS swap without spawning any shell or batch script.
pub fn download_verify_and_stage_install(
    release: &ReleaseInfo,
    mut on_progress: impl FnMut(UpdateProgress),
) -> Result<PathBuf, String> {
    // 1. Fail-closed checksum resolution BEFORE touching disk
    let expected_sha256 = if let Some(ref c_url) = release.checksum_asset_url {
        let bytes = winhttp_client::http_get_bytes(c_url, "text/plain", MAX_CHECKSUM_BYTES)?;
        let txt = String::from_utf8(bytes)
            .map_err(|_| "Release checksum asset is not valid UTF-8.".to_owned())?;
        extract_sha256_from_text(&txt).ok_or_else(|| {
            "Release integrity check failed: checksum asset did not contain a SHA-256 digest."
                .to_owned()
        })?
    } else if let Some(ref body_sha) = release.expected_sha256 {
        body_sha.clone()
    } else {
        return Err(
            "Release integrity check failed: no SHA-256 checksum published for this release."
                .to_owned(),
        );
    };

    // 2. Determine target exe and unique staging file in the exact same directory (same volume for atomic rename)
    let live_exe = std::env::current_exe()
        .map_err(|e| format!("Unable to determine running executable path: {e}"))?;
    let staged_exe = append_suffix(&live_exe, &format!(".new.{}", std::process::id()));
    if staged_exe.exists() {
        let _ = fs::remove_file(&staged_exe);
    }

    struct TempGuard(Option<PathBuf>);
    impl Drop for TempGuard {
        fn drop(&mut self) {
            if let Some(ref p) = self.0 {
                let _ = fs::remove_file(p);
            }
        }
    }
    let mut temp_guard = TempGuard(Some(staged_exe.clone()));

    // 3. Stream download with running SHA-256 calculation
    let (_written, actual_sha256) = winhttp_client::http_download_to_file(
        &release.download_url,
        &staged_exe,
        MAX_UPDATE_BINARY_BYTES,
        &mut |downloaded, total| {
            on_progress(UpdateProgress::Downloading { downloaded, total });
        },
    )?;

    // 4. Fail-closed verification: constant-time SHA-256 match + PE header check
    on_progress(UpdateProgress::Verifying);
    if !constant_time_hex_eq(&actual_sha256, &expected_sha256) {
        return Err(
            "SHA-256 verification failed: downloaded executable does not match the release checksum."
                .to_owned(),
        );
    }

    let mut head = [0u8; 4096];
    let mut f = File::open(&staged_exe)
        .map_err(|e| format!("Failed opening downloaded file for PE verification: {e}"))?;
    let n = f
        .read(&mut head)
        .map_err(|e| format!("Failed reading downloaded PE header: {e}"))?;
    drop(f);
    verify_windows_pe_header(&head[..n])?;

    // 5. Atomic self-swap
    on_progress(UpdateProgress::Installing);
    swap_executable_atomically(&live_exe, &staged_exe)?;
    temp_guard.0 = None;
    Ok(live_exe)
}

/// Launches the newly installed binary directly with zero shell invocation.
pub fn launch_updated_binary(exe_path: &Path) -> std::io::Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    std::process::Command::new(exe_path).args(args).spawn()?;
    Ok(())
}

/// Removes leftover `<exe>.old` left behind by an earlier self-update once the old process exits.
pub fn cleanup_previous_binary() {
    let Ok(live_exe) = std::env::current_exe() else {
        return;
    };
    let old_exe = append_suffix(&live_exe, ".old");
    if !old_exe.exists() {
        return;
    }
    std::thread::Builder::new()
        .name("rdp-update-cleanup".to_owned())
        .spawn(move || {
            for _ in 0..8 {
                if fs::remove_file(&old_exe).is_ok() || !old_exe.exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_compares_semver_tags() {
        let a = SemVer::parse("v0.18.5").expect("a");
        let b = SemVer::parse("0.19.0").expect("b");
        let c = SemVer::parse("v0.19.0-rc1+build4").expect("c");
        assert!(a < b);
        assert_eq!(b, c);
        assert_eq!(SemVer::parse("invalid"), None);
        assert_eq!(SemVer::parse("1.2"), None);
    }

    #[test]
    fn enforces_strict_https_github_allowlist() {
        assert!(is_allowed_https_url(
            "https://api.github.com/repos/hamedhdd/RustRDP/releases/latest"
        )
        .is_ok());
        assert!(is_allowed_https_url(
            "https://objects.githubusercontent.com/github-production-release-asset/123"
        )
        .is_ok());
        assert!(is_allowed_https_url("https://github.com:443/hamedhdd/RustRDP").is_ok());

        for bad in [
            "http://github.com/hamedhdd/RustRDP",
            "file:///C:/Windows/System32/calc.exe",
            "https://evil.com/RustRDP.exe",
            "https://github.com.evil.com/RustRDP.exe",
            "https://user@github.com/hamedhdd/RustRDP",
            "https://github.com:8443/hamedhdd/RustRDP",
            "https://github.com/bad url",
        ] {
            assert!(is_allowed_https_url(bad).is_err(), "expected err for {bad}");
        }
    }

    #[test]
    fn extracts_and_compares_sha256_digests_safely() {
        let sha = "4E3A95BE8B3C1CD4F2045A87AA0F4D34CC8876DE10383E9DCD8270D1A50E85FA";
        let markdown = format!(
            "### Checksum\n- **File**: `RustRDP.exe`\n- **SHA-256**: `{sha}`\n"
        );
        assert_eq!(extract_sha256_from_text(&markdown).as_deref(), Some(sha));

        let sha_file = format!("{}  RustRDP.exe\n", sha.to_ascii_lowercase());
        assert_eq!(extract_sha256_from_text(&sha_file).as_deref(), Some(sha));

        assert!(constant_time_hex_eq(sha, &sha.to_ascii_lowercase()));
        assert!(!constant_time_hex_eq(
            sha,
            "0000000000000000000000000000000000000000000000000000000000000000"
        ));
    }

    #[test]
    fn validates_windows_pe_header_signature() {
        let mut pe = vec![0u8; 256];
        pe[0] = b'M';
        pe[1] = b'Z';
        pe[60..64].copy_from_slice(&0x80u32.to_le_bytes());
        pe[0x80..0x84].copy_from_slice(b"PE\0\0");
        assert!(verify_windows_pe_header(&pe).is_ok());

        assert!(verify_windows_pe_header(b"<html>bad</html>").is_err());
        assert!(verify_windows_pe_header(b"MZ").is_err());
    }

    #[test]
    fn parses_github_release_json_and_rejects_untrusted_hosts() {
        let sha = "4E3A95BE8B3C1CD4F2045A87AA0F4D34CC8876DE10383E9DCD8270D1A50E85FA";
        let json = format!(
            r#"{{
                "tag_name": "v0.19.1",
                "name": "RustRDP v0.19.1",
                "body": "SHA-256: `{sha}`",
                "draft": false,
                "prerelease": false,
                "html_url": "https://github.com/hamedhdd/RustRDP/releases/tag/v0.19.1",
                "assets": [
                    {{
                        "name": "RustRDP.exe",
                        "browser_download_url": "https://github.com/hamedhdd/RustRDP/releases/download/v0.19.1/RustRDP.exe",
                        "size": 23060992
                    }},
                    {{
                        "name": "RustRDP.exe.sha256",
                        "browser_download_url": "https://github.com/hamedhdd/RustRDP/releases/download/v0.19.1/RustRDP.exe.sha256",
                        "size": 78
                    }}
                ]
            }}"#
        );

        match parse_github_release_json(&json, SemVer::parse("0.19.0").unwrap()).unwrap() {
            UpdateCheckOutcome::UpdateAvailable(rel) => {
                assert_eq!(rel.version, SemVer::parse("0.19.1").unwrap());
                assert_eq!(rel.expected_sha256.as_deref(), Some(sha));
                assert!(rel.checksum_asset_url.is_some());
            }
            other => panic!("expected UpdateAvailable, got {other:?}"),
        }

        match parse_github_release_json(&json, SemVer::parse("0.19.1").unwrap()).unwrap() {
            UpdateCheckOutcome::UpToDate { .. } => {}
            other => panic!("expected UpToDate, got {other:?}"),
        }

        let untrusted = json.replace("https://github.com/hamedhdd", "https://evil.example.com/hamedhdd");
        assert!(parse_github_release_json(&untrusted, SemVer::parse("0.19.0").unwrap()).is_err());
    }

    #[test]
    fn swaps_and_cleans_executable_atomically_in_temp_dir() {
        let dir = std::env::temp_dir().join(format!("rustrdp_upd_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let live = dir.join("RustRDP.exe");
        let staged = dir.join("RustRDP.exe.new.123");
        fs::write(&live, b"old-binary").expect("write old");
        fs::write(&staged, b"new-binary").expect("write new");

        swap_executable_atomically(&live, &staged).expect("atomic swap");
        assert_eq!(fs::read(&live).expect("read new"), b"new-binary");
        assert_eq!(
            fs::read(append_suffix(&live, ".old")).expect("read old"),
            b"old-binary"
        );
        assert!(!staged.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
