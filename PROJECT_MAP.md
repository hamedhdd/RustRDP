# PROJECT_MAP.md

## 1. Directory Tree & Component Index

```text
rust-rdp-client/
├── .cargo/config.toml  # Static CRT (+crt-static) on x86_64-pc-windows-msvc for zero VC++ Redistributable dependency
├── assets/
│   ├── banner.jpg      # Hero banner image displayed at the top of README.md
│   ├── icon_256.png    # Embedded 256×256 transparent Fluent 2 app icon for runtime window viewports
│   └── RustRDP.ico     # Multi-size (16..256px) Windows icon embedded into RustRDP.exe
├── build.rs            # Embeds assets/RustRDP.ico and PE product metadata into RustRDP.exe via winresource
├── Cargo.toml          # Pure-Rust dependencies & RustRDP binary target (incl. windows 0.58 Media Foundation)
├── Cargo.lock          # Locked dependency graph (pins picky-krb 0.11.0 for sspi 0.16.1 compatibility)
├── README.md           # Project overview, build instructions, and CLI runbook
├── CHANGELOG.md        # Keep a Changelog history
├── PROJECT_MAP.md      # Living codebase map
└── src/
    ├── main.rs         # Composition root: Windows GUI subsystem, CLI parsing, logging, update cleanup, headless vs GUI
    ├── artwork.rs      # Procedural cobalt bloom PC card texture & crisp 1.5px vector UI / key / RDP toolbar icon painters
    ├── audio.rs        # Self-contained [MS-RDPEA] RDPSND engine (AUDIO_PLAYBACK_DVC + static rdpsnd + IMA/MS-ADPCM decoders + Win32 waveOut playback)
    ├── clearcodec.rs   # Pure-Rust [MS-RDPEGFX] ClearCodec decoder (glyph cache, residual RLE, V-bar bands, Raw/RLEX/NSCodec subcodecs)
    ├── config.rs       # CliArgs, RdpConfig, BandwidthPreset, ColorDepth, AudioMode, ExperienceConfig (incl. adaptive_gfx), LocalResourcesConfig
    ├── credentials.rs  # Secure Password Store backed by Windows Credential Manager (CredWriteW/CredReadW/CredDeleteW, DPAPI) + volatile zeroization
    ├── dvc.rs          # Custom [MS-RDPEDYC] V2 DVC manager (EchoDvc, RdpGfxDvc, AUDIO_PLAYBACK_DVC, active-channel alias guard, ZGFX, DISP)
    ├── egfx.rs         # [MS-RDPEGFX] Adaptive Graphics Pipeline DVC (H.264 AVC420, ClearCodec, RFX, Planar, FrameAcknowledge flow control)
    ├── error.rs        # Typed RdpClientError, connection/auth/network error classifier (classify_connection_error), and source-chain formatter
    ├── graphics.rs     # Multi-backend graphics engine selector & safe fallback (Auto, DX12, Vulkan, OpenGL glow, OpenGL ES wgpu, DX12 WARP, CPU Direct GDI) + VSync modes + adapter scanner
    ├── h264_mf.rs      # Native Windows Media Foundation low-latency H.264 decoder (CLSID_CMSH264DecoderMFT) & NV12 -> RGBA32 converter
    ├── keyboard_hook.rs # Zero-interference dual-layer capture: dedicated WH_KEYBOARD_LL thread + foreground RIDEV_NOHOTKEYS WM_INPUT + WM_ACTIVATE disarm + Alt+PageUp/PageDown switching
    ├── tls.rs          # Pure-Rust TLS upgrade (rustls) & server public key extraction
    ├── monitors.rs     # Win32 EnumDisplayMonitors enumeration, virtual desktop bounds, MS-RDPEDISP multi-monitor layout
    ├── network.rs      # DirectNetworkClient implementing ironrdp_tokio::AsyncNetworkClient
    ├── rdp_file.rs     # Standard Windows .rdp file importer (UTF-8 & UTF-16LE) and exporter
    ├── clipboard.rs    # Pure-Rust DirectCliprdrBackend (bidirectional CF_UNICODETEXT + CF_HDROP file/folder copy with FD_PROGRESSUI)
    ├── drive.rs        # Cross-platform sandboxed LocalDriveBackend implementing RdpdrBackend
    ├── connector.rs    # X.224 -> TLS (TOFU SPKI) -> GfxHandshakeStream (SUPPORT_DYN_VC_GFX_PROTOCOL) CredSSP/MCS -> CLIPRDR/RDPDR/RDPSND/DVC V2 (EGFX+Audio+ECHO+DISP)
    ├── input.rs        # Fallback egui mouse/keyboard/modifier/wheel -> IronRDP FastPathInputEvent translator & release_all helper
    ├── renderer.rs     # Zero-lag coalesced SharedFramebuffer (single-pass ColorImage upload, dirty-rect merging, direct XRGB BitBlt), PNG export
    ├── session.rs      # Buffered PDU draining loop, immediate DVC ack flush, FrameMarker batching, live codec & Perf(5s) telemetry, DeactivateAll
    ├── session_window.rs # Independent RDP session viewport (show_viewport_deferred on GPU, direct-blit GDI in CPU mode, canvas-aware hook focus gating, connection bar)
    ├── software_host.rs  # Direct zero-copy Win32 GDI BitBlt host (winit + softbuffer present_with_damage + egui chrome)
    ├── storage.rs      # Multi-PC ProfileStore + SavedCredentialMeta + auto_check_updates persistence (never stores passwords)
    ├── telemetry.rs    # Lock-minimal SessionTelemetry (live codec/audio state, EGFX FPS/decode counters, privacy-safe %APPDATA%\RustRDP\session.log)
    ├── theme.rs        # Windows 11 Fluent 2 Dark tokens & native Segoe UI / Cascadia Mono font loader
    ├── updater.rs      # Verified GitHub Releases auto-updater (WinHTTP TLS 1.2/1.3, host allow-list, SHA-256 + PE validation, atomic NTFS swap)
    └── gui.rs          # Windows 11 Devices gallery, Password store, Settings -> Updates, Add/Edit PC flow, and multi-session orchestration
```

## 2. Data & Telemetry Flow

1. **Startup, Config & Auto-Update (`main.rs`, `updater.rs`, `credentials.rs`)**: `main.rs` cleans up any previous `.old` executable left after a self-update, parses `CliArgs` -> `RdpConfig::from_cli`, and launches the GUI where `RdpClientApp` runs a non-blocking GitHub `/releases/latest` check (`updater.rs`) when `auto_check_updates` is enabled and resolves saved passwords on demand from Windows Credential Manager (`credentials.rs`).
2. **Handshake (`connector.rs`)**:
   - `TcpStream::connect` -> `TokioFramed`
   - `connect_begin` (X.224 Negotiation)
   - `tls::upgrade_to_tls` (`rustls` TLS upgrade + SPKI extraction)
   - `connect_finalize` via `GfxHandshakeStream` (CredSSP/NLA via `sspi`, patches `MCS ConnectInitial` with `SUPPORT_DYN_VC_GFX_PROTOCOL`, Channel Join, Licensing, Capabilities) -> unwrap back to `TokioFramed<RdpTlsStream>`
3. **Active Session (`session.rs` & `egfx.rs` & `audio.rs`)**:
   - Over `DRDYNVC`, `RdpGfxDvc` negotiates `RDPGFX_CAPVERSION_81` (`AVC420` + `SMALL_CACHE` + `THINCLIENT`), decodes H.264 `AVC420` (via `MfH264Decoder`), `ClearCodec` (`clearcodec.rs`), `RemoteFX`, and `Planar` directly into `SharedFramebuffer`, and sends immediate `RDPGFX_FRAME_ACKNOWLEDGE_PDU` flow control so Windows scales quality dynamically for high FPS.
   - Over `AUDIO_PLAYBACK_DVC` / `rdpsnd`, `RdpsndEngine` negotiates `DYNAMIC_QUALITY_MODE` (`0x0000`) with IMA-ADPCM (`0x0011`), MS-ADPCM (`0x0002`), and PCM/IEEE Float fallback into Win32 `waveOut`.
   - For non-EGFX connections, `session.rs` inspects incoming FastPath PDUs (`inspect_fastpath_frame`), drains up to 64 buffered PDUs per wakeup, flushes DVC acks immediately, and coalesces `FrameMarker(Begin..End)` strips atomically into `DecodedImage` before notifying `FramebufferSink`.
   - Receives `FastPathInputEvent` batches from `mpsc::UnboundedReceiver` -> `ActiveStage::process_fastpath_input` -> writes encoded frames to server.
4. **Presentation (`graphics.rs` / `gui.rs` / `session_window.rs` / `renderer.rs`)**:
   - `graphics.rs` probes `wgpu` (DirectX 12 / Vulkan / WARP, restricted to DX12 inside `SM_REMOTESESSION`) before event-loop creation, and automatically falls back to `egui_software_backend` + `softbuffer` (pure-Rust CPU GDI) with a one-shot relaunch safety net if no GPU/WARP surface is available.
   - `SharedFramebuffer::take_pending_color_image` converts pending full/partial regions directly into `egui::ColorImage` in a single pass so the UI uploads at most one `set_partial` texture update per VSync.
   - Active RDP sessions render in separate deferred native OS windows (`show_viewport_deferred`) on GPU or direct-blit full-screen / embedded windows (`software_host.rs`) on CPU GDI fallback, featuring a native icon-only RDP connection bar (Pin, 4-bar Connection Quality popover with live codec & audio status, Minimize, Restore/Fullscreen, Close).
   - Window keyboard/mouse events pass through a zero-interference dual-layer capture engine (`keyboard_hook.rs`: dedicated `WH_KEYBOARD_LL` arm/disarm thread + foreground-only `RIDEV_NOHOTKEYS` `WM_INPUT` fallback when AV/HIPS blocks hooks, `WM_ACTIVATE(WA_INACTIVE)` immediate disarm, live `GetForegroundWindow() == hwnd` checks, unmatched key-up pass-through, and `Alt+PageUp`/`Alt+PageDown` remote window switching) into `SessionCommand::Input` or `InputTranslator` (`input.rs`), while mouse wheel events continue through `forward_input_events` -> `mpsc::UnboundedSender`.

## 3. CLI & Interface Contract

- Binary: `RustRDP` (`target/release/RustRDP.exe`)
- Environment Overrides: `RUSTRDP_RENDERER=[auto|dx12|vulkan|opengl|gles|warp|software]`
- Flags: `--host`, `--port`, `--username`, `--password`, `--domain`, `--width`, `--height`, `--security [auto|nla|tls]`, `--fullscreen`, `--headless`, `--screenshot <PATH>`
