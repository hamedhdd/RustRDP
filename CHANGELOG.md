# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.2.0] - 2026-12-06

### Added
- Interactive `eframe`/`egui` connection launcher UI (launchable with zero CLI args) featuring host/`host:port`, port, username, masked password toggle, domain, resolution presets, security selector, inline error banner, and `Disconnect` toolbar.
- `parse_host_and_port` in `config.rs` supporting `host:port`, `[ipv6]:port`, and bare hostnames with `--port`.

### Changed
- Replaced `winit` + `softbuffer` windowing with `eframe`/`egui` (`0.31`) for interactive UI and direct RGBA32 texture rendering.
- Updated `input.rs` to translate `egui` pointer, wheel, key, and modifier events into IronRDP FastPath scancodes.

### Fixed
- Fixed `host:port` strings (e.g. `ww.workspace.abrha.online:20574`) appending `:3389` onto the address instead of extracting the custom port.

## [0.1.0] - 2026-12-06

### Added
- Pure-Rust RDP client implementation using `ironrdp 0.13.0`, `ironrdp-tokio 0.7.0`, and `ironrdp-tls 0.2.0` (`rustls`), with zero dependency on Windows `mstsc` libraries.
- Modular SOLID architecture across `config`, `error`, `tls`, `network`, `connector`, `input`, `renderer`, `session`, `gui`, and `main`.
- Interactive GUI window using `winit` + `softbuffer` with XT Set-1 keyboard scancode and mouse/wheel forwarding.
- Headless execution (`--headless`) and PNG screenshot export (`--screenshot`) support.
- Unit tests for CLI configuration validation, input translation, and RGBA-to-ARGB framebuffer conversion.
