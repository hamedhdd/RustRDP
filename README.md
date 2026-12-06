# rust-rdp-client

A 100% pure-Rust Remote Desktop Protocol (RDP) client powered by [IronRDP](https://github.com/Devolutions/IronRDP), `tokio`, `rustls`, and `eframe`/`egui`. It does **not** use Windows `mstsc.exe`, `mstscax.dll`, ActiveX/COM RDP controls, or FreeRDP C libraries.

## Architecture Overview

- **Protocol & Security**: Pure-Rust X.224, MCS, GCC, CredSSP/NLA (`sspi`), TLS (`rustls` via `ironrdp-tls`), and FastPath graphics/input (`ironrdp`).
- **Async Transport**: Single-threaded `tokio::task::LocalSet` runtime driving `TokioFramed<TlsStream<TcpStream>>` cleanly alongside the `eframe` GUI thread.
- **Interactive GUI & Input**: Native `eframe`/`egui` connection launcher (supports `host:port`, custom `--port`, masked password with Show/Hide, resolution presets + physical monitor fit, last-login persistence excluding passwords, security mode, inline error banners, and Disconnect/Reconnect) + live RGBA32 remote desktop canvas with hidden local cursor over the remote screen, Windows-RDP-style fullscreen floating bar, and XT Set-1 scancode keyboard/mouse/wheel forwarding.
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
