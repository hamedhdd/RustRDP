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
    ├── artwork.rs      # Procedural cobalt bloom PC card texture & crisp 1.5px vector UI / RDP toolbar icon painters
    ├── audio.rs        # Self-contained [MS-RDPEA] RDPSND engine (AUDIO_PLAYBACK_DVC + static rdpsnd + Win32 waveOut playback)
    ├── config.rs       # CliArgs, RdpConfig, BandwidthPreset, ColorDepth, AudioMode, ExperienceConfig, LocalResourcesConfig
    ├── error.rs        # Typed RdpClientError, connection/auth/network error classifier (classify_connection_error), and source-chain formatter
    ├── graphics.rs     # Multi-backend graphics engine selector & safe fallback (Auto, DX12, Vulkan, OpenGL glow, OpenGL ES wgpu, DX12 WARP, CPU Direct GDI) + VSync modes + adapter scanner
    ├── tls.rs          # Pure-Rust TLS upgrade (rustls) & server public key extraction
    ├── monitors.rs     # Win32 EnumDisplayMonitors enumeration, virtual desktop bounds, MS-RDPEDISP multi-monitor layout
    ├── network.rs      # DirectNetworkClient implementing ironrdp_tokio::AsyncNetworkClient
    ├── rdp_file.rs     # Standard Windows .rdp file importer (UTF-8 & UTF-16LE) and exporter
    ├── clipboard.rs    # Pure-Rust DirectCliprdrBackend (bidirectional CF_UNICODETEXT + CF_HDROP file/folder copy with FD_PROGRESSUI)
    ├── drive.rs        # Cross-platform sandboxed LocalDriveBackend implementing RdpdrBackend
    ├── connector.rs    # X.224 -> TLS (SPKI SHA-256 TOFU + RTT measurement) -> CredSSP/NLA -> MCS/Capabilities + CLIPRDR/RDPDR/RDPSND/DISP channels
    ├── input.rs        # egui mouse/keyboard/modifier/wheel -> IronRDP FastPathInputEvent translator
    ├── renderer.rs     # Zero-lag coalesced SharedFramebuffer (dirty-rect merging, direct XRGB BitBlt & overlay restore), PNG export
    ├── session.rs      # ActiveStage PDU loop, dirty-rect extraction, DeactivateAll reactivation, CLIPRDR/DISP/Disconnect commands
    ├── session_window.rs # Independent RDP session viewport (show_viewport_deferred on GPU, direct-blit GDI in CPU mode, icon-only RDP connection bar + Connection Quality popover)
    ├── software_host.rs  # Direct zero-copy Win32 GDI BitBlt host (winit + softbuffer present_with_damage + egui chrome)
    ├── storage.rs      # Multi-PC ProfileStore persistence (profiles.json, excluding passwords) + renderer/VSync settings + legacy migration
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
   - Active RDP sessions render in separate deferred native OS windows (`show_viewport_deferred`) on GPU or direct-blit full-screen / embedded windows (`software_host.rs`) on CPU GDI fallback, featuring a native icon-only RDP connection bar (Pin, 4-bar Connection Quality popover, Minimize, Restore/Fullscreen, Close).
   - Window keyboard/mouse events pass through `InputTranslator` -> `mpsc::UnboundedSender`.

## 3. CLI & Interface Contract

- Binary: `RustRDP` (`target/release/RustRDP.exe`)
- Environment Overrides: `RUSTRDP_RENDERER=[auto|dx12|vulkan|opengl|gles|warp|software]`
- Flags: `--host`, `--port`, `--username`, `--password`, `--domain`, `--width`, `--height`, `--security [auto|nla|tls]`, `--fullscreen`, `--headless`, `--screenshot <PATH>`
