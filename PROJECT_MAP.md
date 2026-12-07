# PROJECT_MAP.md

## 1. Directory Tree & Component Index

```text
rust-rdp-client/
├── .cargo/config.toml  # Static CRT (+crt-static) on x86_64-pc-windows-msvc for zero VC++ Redistributable dependency
├── assets/
│   ├── icon_256.png    # Embedded 256×256 transparent Fluent 2 app icon for runtime window viewports
│   └── RustRDP.ico     # Multi-size (16..256px) Windows icon embedded into RustRDP.exe
├── build.rs            # Embeds assets/RustRDP.ico and PE product metadata into RustRDP.exe via winresource
├── Cargo.toml          # Pure-Rust dependencies & RustRDP binary target
├── Cargo.lock          # Locked dependency graph (pins picky-krb 0.11.0 for sspi 0.16.1 compatibility)
├── README.md           # Project overview, build instructions, and CLI runbook
├── CHANGELOG.md        # Keep a Changelog history
├── PROJECT_MAP.md      # Living codebase map
└── src/
    ├── main.rs         # Composition root: Windows GUI subsystem, CLI parsing, logging, headless vs GUI
    ├── artwork.rs      # Procedural cobalt bloom PC card texture & vector UI icon painters
    ├── config.rs       # CliArgs, RdpConfig, BandwidthPreset, ColorDepth, AudioMode, ExperienceConfig, LocalResourcesConfig
    ├── error.rs        # Typed RdpClientError enum via thiserror
    ├── graphics.rs     # Multi-tier graphics probe & fallback: wgpu (DX12/Vulkan/WARP) -> pure-Rust CPU GDI software backend
    ├── tls.rs          # Pure-Rust TLS upgrade (rustls) & server public key extraction
    ├── monitors.rs     # Win32 EnumDisplayMonitors enumeration, virtual desktop bounds, MS-RDPEDISP multi-monitor layout
    ├── network.rs      # DirectNetworkClient implementing ironrdp_tokio::AsyncNetworkClient
    ├── rdp_file.rs     # Standard Windows .rdp file importer (UTF-8 & UTF-16LE) and exporter
    ├── clipboard.rs    # NativeClipboardHost wrapping ironrdp-cliprdr-native WinClipboard
    ├── drive.rs        # Cross-platform sandboxed LocalDriveBackend implementing RdpdrBackend
    ├── connector.rs    # X.224 -> TLS -> CredSSP/NLA -> MCS/Capabilities + CLIPRDR/RDPDR/RDPSND/DISP channels
    ├── input.rs        # egui mouse/keyboard/modifier/wheel -> IronRDP FastPathInputEvent translator
    ├── renderer.rs     # Zero-lag coalesced SharedFramebuffer (dirty-rect merging, single GPU upload per VSync), PNG export
    ├── session.rs      # ActiveStage PDU loop, dirty-rect extraction, DeactivateAll reactivation, CLIPRDR/DISP commands
    ├── session_window.rs # Separate OS RDP session viewport (show_viewport_deferred on GPU, direct-blit GDI in CPU mode)
    ├── software_host.rs  # Direct zero-copy Win32 GDI BitBlt host (winit + softbuffer present_with_damage + egui chrome)
    ├── storage.rs      # Multi-PC ProfileStore persistence (profiles.json, excluding passwords) + legacy migration
    ├── theme.rs        # Windows 11 Fluent 2 Dark tokens & native Segoe UI / Cascadia Mono font loader
    └── gui.rs          # Windows 11 Devices gallery main window, Add/Edit PC flow, and multi-session orchestration
```

## 2. Data & Telemetry Flow

1. **Startup & Config**: `main.rs` parses `CliArgs` -> `RdpConfig::from_cli`.
2. **Handshake (`connector.rs`)**:
   - `TcpStream::connect` -> `TokioFramed`
   - `connect_begin` (X.224 Negotiation)
   - `tls::upgrade_to_tls` (`rustls` TLS upgrade + SPKI extraction)
   - `connect_finalize` (CredSSP/NLA via `sspi`, MCS Connect, Channel Join, Licensing, Capabilities)
3. **Active Session (`session.rs`)**:
   - Reads server PDUs via `framed.read_pdu()` -> `ActiveStage::process` -> updates `DecodedImage` (`PixelFormat::RgbA32`).
   - Publishes `FrameSnapshot` to `FramebufferSink` (`WatchFramebufferSink`).
   - Receives `FastPathInputEvent` batches from `mpsc::UnboundedReceiver` -> `ActiveStage::process_fastpath_input` -> writes encoded frames to server.
4. **Presentation (`graphics.rs` / `gui.rs` / `session_window.rs` / `renderer.rs`)**:
   - `graphics.rs` probes `wgpu` (DirectX 12 / Vulkan / WARP, restricted to DX12 inside `SM_REMOTESESSION`) before event-loop creation, and automatically falls back to `egui_software_backend` + `softbuffer` (pure-Rust CPU GDI) with a one-shot relaunch safety net if no GPU/WARP surface is available.
   - `SharedFramebufferSink` coalesces dirty rects in-place so the UI uploads at most one `set_partial` texture update per VSync.
   - Active RDP sessions render in separate native OS windows (`ViewportClass::Immediate`) on GPU/WARP or embedded windows / full-screen areas (`ViewportClass::Embedded`) on the CPU GDI fallback.
   - Window keyboard/mouse events pass through `InputTranslator` -> `mpsc::UnboundedSender`.

## 3. CLI & Interface Contract

- Binary: `RustRDP` (`target/release/RustRDP.exe`)
- Environment Overrides: `RUSTRDP_RENDERER=[auto|wgpu|software]`
- Flags: `--host`, `--port`, `--username`, `--password`, `--domain`, `--width`, `--height`, `--security [auto|nla|tls]`, `--fullscreen`, `--headless`, `--screenshot <PATH>`
