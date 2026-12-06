# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.4.0] - 2026-12-06

### Added
- `storage.rs` module persisting last connection settings (`host`, `port`, `username`, `domain`, resolution, security, full-screen preference) to `%APPDATA%\rust-rdp-client\last_session.json` (or `$XDG_CONFIG_HOME` / `~/.config`), strictly excluding passwords and auto-focusing the password input on relaunch.

### Changed
- Full-screen sessions now compute exact physical monitor pixels (`monitor_size * pixels_per_point`, rounded to even RDP dimensions) so full screen fits the current monitor 1:1.
- Removed the protocol/engine metadata block from the left launcher rail in favor of display monitor info and keyboard shortcuts.

### Fixed
- Hidden the local OS mouse cursor (`CursorIcon::None`) while hovering over the remote desktop canvas (and restored `CursorIcon::Default` over the floating connection bar and toolbar) to eliminate double cursors.

## [0.3.0] - 2026-12-06

### Added
- Windows-RDP-style full-screen mode (`--fullscreen`, `"Start in full screen"` toggle, `F11` / `Ctrl+Alt+F` toggle shortcuts, `"Fit monitor"` resolution preset, and an auto-hide/pinnable centered floating connection bar in full screen).
- Split native desktop launcher layout (248px Graphite left rail with protocol stack & shortcut keycaps + fluid right connection workspace).

### Changed
- Applied all 9 Unslop passes and Impeccable Operate-mode craft: true Graphite neutral ramp (`#0F0F10` / `#141415` / `#19191B` / `#232325`), strict 4px spacing grid, nested radius math, off-white primary button on dark, flat vector monitor mark, Enter-to-connect submission, and generic RFC placeholder text.
- Enabled `#![cfg_attr(all(not(test), target_os = "windows"), windows_subsystem = "windows")]` so launching the GUI on Windows no longer spawns a separate terminal console window.

## [0.2.0] - 2026-12-06

### Added
- Interactive `eframe`/`egui` connection launcher UI (launchable with zero CLI args) featuring host/`host:port`, port, username, masked password toggle, domain, resolution presets, security selector, inline error banner, and `Disconnect` toolbar.
- `parse_host_and_port` in `config.rs` supporting `host:port`, `[ipv6]:port`, and bare hostnames with `--port`.

### Changed
- Replaced `winit` + `softbuffer` windowing with `eframe`/`egui` (`0.31`) for interactive UI and direct RGBA32 texture rendering.
- Updated `input.rs` to translate `egui` pointer, wheel, key, and modifier events into IronRDP FastPath scancodes.

### Fixed
- Fixed `host:port` strings (e.g. `rdp.example.com:20574`) appending `:3389` onto the address instead of extracting the custom port.

## [0.1.0] - 2026-12-06

### Added
- Pure-Rust RDP client implementation using `ironrdp 0.13.0`, `ironrdp-tokio 0.7.0`, and `ironrdp-tls 0.2.0` (`rustls`), with zero dependency on Windows `mstsc` libraries.
- Modular SOLID architecture across `config`, `error`, `tls`, `network`, `connector`, `input`, `renderer`, `session`, `gui`, and `main`.
- Interactive GUI window using `winit` + `softbuffer` with XT Set-1 keyboard scancode and mouse/wheel forwarding.
- Headless execution (`--headless`) and PNG screenshot export (`--screenshot`) support.
- Unit tests for CLI configuration validation, input translation, and RGBA-to-ARGB framebuffer conversion.
