# rust-rdp-client

A 100% pure-Rust Remote Desktop Protocol (RDP) client powered by [IronRDP](https://github.com/Devolutions/IronRDP), `tokio`, `rustls`, and `eframe`/`egui`. It does **not** use Windows `mstsc.exe`, `mstscax.dll`, ActiveX/COM RDP controls, or FreeRDP C libraries.

## Architecture Overview

- **Protocol & Security**: Pure-Rust X.224, MCS, GCC, CredSSP/NLA (`sspi`), TLS (`rustls` via `ironrdp-tls`), and FastPath graphics/input (`ironrdp`).
- **Async Transport**: Single-threaded `tokio::task::LocalSet` runtime driving `TokioFramed<TlsStream<TcpStream>>` cleanly alongside the `eframe` GUI thread.
- **Windows-App Devices Gallery & Multi-PC Library**: Slim icon rail (`Favorites`, `Devices`, `+ Add`, `Settings`), searchable & sortable Remote PCs grid/list view with procedural bloom cards, favorite stars, `...` menus, per-PC tabbed editor (`General`, `Display & Monitors`, `Local resources`, `Experience`), and passwordless JSON profile persistence (`profiles.json`).
- **Multi-Monitor & Non-Disruptive Borderless Fullscreen**: Enumerates all physical displays via Win32 `EnumDisplayMonitors`, supports Single / All monitors / Selected monitors with MS-RDPEDISP `DisplayControlMonitorLayout`, and uses borderless windowed fullscreen (`Decorations(false)` + virtual desktop bounds) so switching fullscreen never disturbs other open Windows RDP (`mstsc`) windows.
- **Low-Latency Rendering & Input**: Local PC hardware cursor (zero remote pointer lag), dirty-rect partial GPU texture updates (`set_partial`), mouse-move coalescing, and `opt-level = 2` dependency optimization.
- **Redirection & Bandwidth Control**: Native Windows clipboard redirection (`CLIPRDR`), local folder/drive redirection (`RDPDR` + `RDPSND`), remote audio routing, dynamic display resize (`DISP`), color depth selection (`32`/`24`/`16`-bit), and Windows RDP bandwidth/experience presets (`LAN`, `Broadband`, `Modem`, `Custom`).
- **Headless & Screenshot Mode**: Supports `--headless` and `--screenshot <path.png>` for automated verification without opening a GUI window.

## Prerequisites

- Rust toolchain (`rustc` 1.88.0+ / `cargo`)
- Network access to a target RDP server (TCP port `3389` by default)

## Build & Test

```powershell
cargo build --release
cargo test
```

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
