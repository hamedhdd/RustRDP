# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.0] - 2026-12-06

### Added
- Pure-Rust RDP client implementation using `ironrdp 0.13.0`, `ironrdp-tokio 0.7.0`, and `ironrdp-tls 0.2.0` (`rustls`), with zero dependency on Windows `mstsc` libraries.
- Modular SOLID architecture across `config`, `error`, `tls`, `network`, `connector`, `input`, `renderer`, `session`, `gui`, and `main`.
- Interactive GUI window using `winit` + `softbuffer` with XT Set-1 keyboard scancode and mouse/wheel forwarding.
- Headless execution (`--headless`) and PNG screenshot export (`--screenshot`) support.
- Unit tests for CLI configuration validation, input translation, and RGBA-to-ARGB framebuffer conversion.
