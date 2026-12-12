<p align="center">
  <img src="assets/banner.jpg" alt="RustRDP — Pure-Rust Remote Desktop Client" width="100%" />
</p>

# RustRDP

A 100% pure-Rust Remote Desktop Protocol (RDP) client (`RustRDP.exe`) powered by [IronRDP](https://github.com/Devolutions/IronRDP), `tokio`, `rustls`, `eframe`/`wgpu`, and a built-in pure-Rust CPU GDI fallback (`egui_software_backend` + `softbuffer`). It does **not** use Windows `mstsc.exe`, `mstscax.dll`, ActiveX/COM RDP controls, or FreeRDP C libraries.

## Architecture Overview

- **Protocol & Security**: Pure-Rust X.224, MCS, GCC, CredSSP/NLA (`sspi`), TLS (`rustls` via `ironrdp-tls`) with **Trust-On-First-Use (TOFU) SHA-256 certificate verification** before sending credentials, handshake timeouts, structured authentication vs. network error classification (with inline credential retry on sign-in failure), **Secure Password Store** backed by **Windows Credential Manager** (OS DPAPI-encrypted reusable vault accounts & optional per-PC remembered passwords with volatile memory zeroization — never stored in `profiles.json`), **verified GitHub Auto-Updater** (WinHTTP TLS 1.2/1.3, strict GitHub/GitHubusercontent allow-listed redirects, constant-time SHA-256 + Windows PE verification, and zero-shell atomic binary replacement), and FastPath graphics/input (`ironrdp`).
- **Auto-Reconnect & `.rdp` Interoperability**: Automatic exponential-backoff reconnect on network drops, live FPS/codec HUD, **Fit / 1:1** scrollable scaling, Recent PCs sorting, and UTF-8 / UTF-16LE `.rdp` file import (including drag-and-drop) & export.
- **Async Transport**: Single-threaded `tokio::task::LocalSet` runtime driving `TokioFramed<TlsStream<TcpStream>>` cleanly alongside the `eframe` GUI thread.
- **Windows 11 Fluent 2 Gallery & Separate RDP Windows**: Authentic Windows 11 Dark theme (`Segoe UI` + `Cascadia Mono` system fonts, dark native titlebars, Fluent 2 Mica/Layer surfaces, `#60CDFF` accent, Pivot tabs). Each RDP session opens in its own independent native OS window (`show_viewport_deferred`) with a classic icon-only RDP top connection bar (Pin, 4-bar Connection Quality signal icon with live latency/FPS/codec popover, Minimize, Restore/Fullscreen, and Close) while the main Devices gallery stays open and supports multiple concurrent sessions, live `Connected` card badges, search, sorting, favorites, and passwordless `profiles.json` persistence.
- **Multi-Monitor & Non-Disruptive Borderless Fullscreen**: Enumerates all physical displays via Win32 `EnumDisplayMonitors`, supports Single / All monitors / Selected monitors with MS-RDPEDISP `DisplayControlMonitorLayout`, and uses borderless windowed fullscreen (`Decorations(false)` + virtual desktop bounds) so switching fullscreen never disturbs other open Windows RDP (`mstsc`) windows.
- **Adaptive Graphics Pipeline & Low-Latency Streaming**: Negotiates **`[MS-RDPEGFX]` (`Microsoft::Windows::RDS::Graphics`)** via `SUPPORT_DYN_VC_GFX_PROTOCOL` (`RDPGFX_CAPVERSION_81` with Windows Media Foundation low-latency **H.264 `AVC420`**, pure-Rust **`ClearCodec`**, **RemoteFX**, **Planar**, and `FrameAcknowledge` dynamic bitrate adaptation) with **RemoteFX Video Mode (`CARDP_CAPS_CAPTURE_NON_CAC` + `RLGR3`/`RLGR1`)**, **QOI**, and **QOIZ** fallbacks over tuned 2 MB TCP buffers with `ECHO` DVC latency probing. Drains buffered PDUs with immediate DVC acks and atomic `FrameMarker(Begin..End)` frame batching, converts updates in a single pass via `SharedFramebuffer::take_pending_color_image`, renders in independent deferred GPU viewports (`show_viewport_deferred`), and lets you switch directly in **Settings** between **Auto**, **DirectX 12 (`wgpu`)**, **Vulkan (`wgpu`)**, **OpenGL (`glow`)**, **OpenGL ES (`wgpu`)**, **DirectX 12 WARP**, and **CPU Direct GDI (`BitBlt`)** plus **Present / VSync** modes (`Auto No VSync`, `Immediate`, `Mailbox`, `VSync FIFO`) with one-click **Apply & restart** and automatic safe fallback.
- **Redirection & Dynamic Bandwidth Control**: Native Windows clipboard redirection (`CLIPRDR`), local folder/drive redirection (`RDPDR` + automatic companion `RDPDR` when audio is enabled), dynamic-bandwidth remote audio (`DYNAMIC_QUALITY_MODE` with pure-Rust **IMA/DVI ADPCM**, **MS-ADPCM**, and uncompressed **PCM/`IEEE_FLOAT`** decoders over `[MS-RDPEDYC]` V2 `AUDIO_PLAYBACK_DVC` + static `RDPSND` via Win32 `waveOut`), zero-interference dual-layer keyboard capture combining a **dedicated `WH_KEYBOARD_LL` thread** with **foreground Win32 Raw Input (`RIDEV_NOHOTKEYS` + `WM_INPUT` + `WM_ACTIVATE(WA_INACTIVE)` immediate disarm)** (`Win` / `Win+*`, `Alt+Tab`, `Alt+Shift+Tab`, `Alt+PageUp` → `Alt+Tab`, `Alt+PageDown` → `Alt+Shift+Tab`, `Alt+Esc`, `Alt+Space`, `Alt+F4`, `Ctrl+Esc`, `Ctrl+Shift+Esc`, `Right Alt`/`AltGr`, `Ctrl+Alt+End` → remote `Ctrl+Alt+Del`, `Ctrl+Alt+Pause`/`Ctrl+Alt+F` fullscreen toggle, unmatched key-up pass-through, lock-key sync, and per-profile `.rdp` `keyboardhook` modes with automatic `Window fallback`; note that if antivirus/HIPS blocks unsigned `WH_KEYBOARD_LL` hooks, `Win`/`Ctrl+Alt+End`/`Alt+PageUp`/`Alt+PageDown` work automatically while native `Alt+Tab` requires adding an exclusion for `RustRDP.exe`), live audio/codec/keyboard diagnostics in the Connection Quality popover, dynamic display resize (`DISP`), color depth selection (`32`/`24`/`16`-bit), and Windows RDP bandwidth/experience presets (`LAN`, `Broadband`, `Modem`, `Custom`).
- **Headless & Screenshot Mode**: Supports `--headless` and `--screenshot <path.png>` for automated verification without opening a GUI window.

## Prerequisites

- Rust toolchain (`rustc` 1.88.0+ / `cargo`)
- Network access to a target RDP server (TCP port `3389` by default)

## Build & Test

```powershell
cargo build --release
cargo test
```

> **Portable Single-File Release & Selectable Renderers**: `.cargo/config.toml` enables `+crt-static` (zero VC++ Redistributable dependency) and `src/graphics.rs` supports **Auto**, **DirectX 12**, **Vulkan**, **OpenGL (`glow`)**, **OpenGL ES (`wgpu`)**, **DirectX 12 WARP**, and **CPU Direct GDI (`softbuffer`)** selectable via **Settings → Graphics renderer** (or `RUSTRDP_RENDERER=auto|dx12|vulkan|opengl|gles|warp|software`) with automatic safe fallback inside GPU-less RDP sessions. Output binary: `target\release\RustRDP.exe`. Fatal startup errors are shown via a native Windows dialog and logged to `%APPDATA%\RustRDP\last_error.log`.

> **Note on `Cargo.lock`**: The included `Cargo.lock` pins `picky-krb` to `0.11.0` to maintain compatibility between `sspi 0.16.1` and `ironrdp 0.13.0` on Rust 1.88.0.

## Usage

### Interactive GUI Window

```powershell
cargo run -- --host 192.168.1.50 --username alice --password "secret" --domain CORP
```

### Headless + PNG Screenshot

```powershell
cargo run -- --host 192.168.1.50 --username alice --password "secret" --headless --screenshot desktop.png
```

### CLI Options

| Flag | Env Var | Default | Description |
| :--- | :--- | :--- | :--- |
| `-H, --host` | `RDP_HOST` | *(required)* | Target RDP server hostname or IP |
| `-P, --port` | `RDP_PORT` | `3389` | Target RDP server TCP port |
| `-u, --username` | `RDP_USERNAME` | *(required)* | Authentication username |
| `-p, --password` | `RDP_PASSWORD` | *(required)* | Authentication password |
| `-d, --domain` | `RDP_DOMAIN` | `None` | Optional Windows/AD domain |
| `--width` | — | `1280` | Requested desktop width (min 200) |
| `--height` | — | `720` | Requested desktop height (min 200) |
| `--security` | — | `auto` | `nla`, `tls`, or `auto` |
| `--fullscreen` | — | `false` | Start session directly in full-screen mode |
| `--headless` | — | `false` | Run without opening a GUI window |
| `--screenshot` | — | `None` | Save first rendered frame as PNG |
