# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.19.0] - 2026-12-12

### Added
- **Secure Password Store (`src/credentials.rs`, `src/storage.rs`, `src/gui.rs`, `src/artwork.rs`)**:
  - Added a dedicated **Password store** navigation section (`Passwords`) backed strictly by **Windows Credential Manager** (`advapi32.dll` `CredWriteW`/`CredReadW`/`CredDeleteW`/`CredFree` with `CRED_TYPE_GENERIC` + `CRED_PERSIST_LOCAL_MACHINE`), providing OS-managed per-user DPAPI encryption with zero plaintext fallback.
  - Supports reusable named credentials (`RustRDP/vault/<id>`) selectable in Add/Edit PC (`Credential source`) across multiple PCs, plus optional per-PC remembered passwords (`RustRDP/pc/<id>`) via PC Editor or **"Remember password securely"** on the connect prompt, enabling one-click connect, automatic secret update on credential retry, and explicit **Forget** / **Delete** cleanup.
  - Added `SavedCredentialMeta`, `PcProfile::credential_id`, `PcProfile::has_stored_secret`, and `ProfileStore::credentials` in `profiles.json` (metadata only — passwords are never persisted to JSON).
- **Verified GitHub Auto-Updater (`src/updater.rs`, `src/main.rs`, `src/gui.rs`, `src/storage.rs`, `Cargo.toml`)**:
  - Added built-in GitHub Releases auto-updating (`https://api.github.com/repos/hamedhdd/RustRDP/releases/latest`) over native Windows **WinHTTP** enforcing HTTPS port 443, TLS 1.2/1.3, manual redirect verification against a strict GitHub / `*.githubusercontent.com` host allow-list, size limits (1 MB JSON / 128 MB binary), and `ProfileStore::auto_check_updates` startup checking.
  - Added **Settings → Updates** card, quiet update banner & rail indicator dot when a newer release exists, live download progress bar, atomic same-volume NTFS executable swap (`RustRDP.exe` → `RustRDP.exe.old`, `<exe>.new.<pid>` → `RustRDP.exe`) with rollback on failure, and startup cleanup of `RustRDP.exe.old` (`updater::cleanup_previous_binary()`).

### Security
- **Fail-Closed Update Verification & Memory Hygiene (`src/updater.rs`, `src/credentials.rs`, `src/gui.rs`)**:
  - Enforced constant-time SHA-256 verification against `RustRDP.exe.sha256` (or release notes checksum) plus Windows PE header (`MZ` + `PE\0\0`) verification before replacing `RustRDP.exe`, with zero shell/batch execution.
  - Added volatile memory zeroization (`zeroize_bytes` / `zeroize_string`) and `Drop` zeroization across credential editors and password prompts.

## [0.18.5] - 2026-12-09

### Added
- **RDP Window-Switching Shortcuts (`Alt+PageUp` / `Alt+PageDown`) (`src/keyboard_hook.rs`, `src/gui.rs`)**:
  - Added standard Microsoft RDP **`Alt+PageUp` → remote `Alt+Tab`** and **`Alt+PageDown` → remote `Alt+Shift+Tab`** translation inside `HookKeyTracker` and documented the shortcut inside Settings → **Keyboard shortcuts**.
  - Because `Alt+PageUp` / `Alt+PageDown` are never intercepted by the local Windows shell or blocked by antivirus HIPS rules, remote window switching remains available even when endpoint security (e.g. ESET Security) suppresses `WH_KEYBOARD_LL`.

### Changed
- **Zero-Interference Dual-Layer Keyboard Capture (`src/keyboard_hook.rs`, `Cargo.toml`)**:
  - Combined the **`v0.18.4` dedicated non-UI `rdp-kbd-hook` thread** (`WH_KEYBOARD_LL` via `WM_HOOK_ARM`/`WM_HOOK_DISARM`) with **foreground-only Win32 Raw Input (`RIDEV_NOHOTKEYS` + `WM_INPUT`) and guarded `GWLP_WNDPROC` subclassing**.
  - `WM_INPUT` captures `Win`, `Win+*`, `Alt+F4`, `Alt+Space`, `Alt+Esc`, `Alt+PageUp`/`Alt+PageDown`, and `Ctrl+Alt+End` → remote `Ctrl+Alt+Del` (`SAS`) automatically whenever endpoint security blocks `WH_KEYBOARD_LL`, and yields via monotonic recency tracking (`ll_recently_active()`, `<150ms`) whenever `WH_KEYBOARD_LL` is active.
  - Updated `capture_mode_status()` labels (`LL hook + Raw Input`, `Low-level hook (active)`, `Raw Input (LL hook blocked)`, `Raw Input + LL hook (ready)`, `Low-level hook (ready)`, `Window fallback`).

### Fixed
- **Eliminated Local Modifier Stickiness & Focus-Loss Leakage (`src/keyboard_hook.rs`)**:
  - Handled **`WM_ACTIVATE(WA_INACTIVE)`** directly inside `session_wnd_proc` to immediately release held remote keys, remove Raw Input (`RIDEV_REMOVE`), restore original `GWLP_WNDPROC`, and post `WM_HOOK_DISARM` with 0ms delay when switching windows.
  - Gated every `session_wnd_proc` interception on live `GetForegroundWindow() == hwnd`, kept unmatched key-up `PassThrough`, and reset `HOOK_PROVEN_LIVE`, `RAW_PROVEN_LIVE`, and `LAST_LL_EVENT_MS` on every disarm so local typing on the host PC is never compromised.

## [0.18.4] - 2026-12-09

### Fixed
- **Zero-Interference Local Typing & Dedicated `WH_KEYBOARD_LL` Arm/Disarm Thread (`src/keyboard_hook.rs`, `Cargo.toml`)**:
  - **Never swallow unmatched key-ups**: Updated `HookKeyTracker::process()` so releasing any key whose press was not swallowed by the remote hook (`!ev.pressed && !pressed_scancodes.contains(...)`, e.g. releasing `Alt` after `Alt+Tab`ing into `RustRDP`) returns `HookDecision::PassThrough` via `CallNextHookEx`, eliminating stuck local modifiers (`Alt`, `Ctrl`, `Shift`, `Win`).
  - **Isolated dedicated `WH_KEYBOARD_LL` thread (`rdp-kbd-hook`)**: Moved `SetWindowsHookExW` / `UnhookWindowsHookEx` off the GPU/`winit` UI thread onto a dedicated message-loop thread driven asynchronously via `WM_HOOK_ARM` / `WM_HOOK_DISARM`. Frame decode or DX12 spikes no longer stall system-wide typing, and the global hook is completely unhooked (`UnhookWindowsHookEx`) the instant `RustRDP` loses foreground focus or disconnects.
  - **Removed Raw Input & `GWLP_WNDPROC` overrides**: Removed `RegisterRawInputDevices(RIDEV_NOHOTKEYS / RIDEV_REMOVE)` and `SetWindowLongPtrW(GWLP_WNDPROC)` subclassing so `winit` retains clean native Raw Input handling, reset `HOOK_PROVEN_LIVE` per armed span so local fallback works seamlessly without dropped keys if AV/HIPS blocks hooks, and updated Connection Quality `Keyboard` labels (`Low-level hook (active)`, `Low-level hook (ready)`, `Window fallback`).

## [0.18.3] - 2026-12-09

### Added
- **Dual-Layer Keyboard Capture (`WH_KEYBOARD_LL` + Foreground Raw Input `RIDEV_NOHOTKEYS` & `GWLP_WNDPROC` Subclass, `src/keyboard_hook.rs`, `src/session_window.rs`, `Cargo.toml`)**:
  - Added foreground Win32 **Raw Input (`WM_INPUT`)** registration with **`RIDEV_NOHOTKEYS`** alongside **`GWLP_WNDPROC` subclassing** (`WM_INPUT`, `WM_SYSKEYDOWN`/`WM_SYSKEYUP`, `WM_KEYDOWN`/`WM_KEYUP`, `WM_SYSCOMMAND` `SC_KEYMENU`, and `WM_NCDESTROY` cleanup) targeting the focused session `HWND`.
  - Automatically falls back to Raw Input whenever endpoint security / HIPS software (e.g., ESET Keyboard Protection) silently blocks `WH_KEYBOARD_LL` (`ll_calls=0`), suppresses local `Win` / `Alt+F4` / `Alt+Space` / `Alt+Esc` shell actions when capturing OS combos, delivers hardware XT Set-1 `MakeCode` events (including `Ctrl+Alt+End` -> remote `Ctrl+Alt+Del`), and yields automatically whenever `WH_KEYBOARD_LL` is active (`HOOK_PROVEN_LIVE`) to avoid duplicate keystrokes.
  - Added pure `raw_keyboard_to_event()` (`0xFF` fake-prefix filter, `RShift`/`RCtrl`/`AltGr` disambiguation) and surfaced live capture status (`Keyboard: Low-level hook` / `Raw Input (LL hook blocked by AV/HIPS)` / `Raw Input + LL hook`) inside the Connection Quality popover.

## [0.18.2] - 2026-12-09

### Fixed
- **UI-Thread Dynamic `WH_KEYBOARD_LL` Installation & Modifier Sync (`src/keyboard_hook.rs`, `src/session_window.rs`)**:
  - Replaced the persistent background hook thread with dynamic `SetWindowsHookExW(WH_KEYBOARD_LL, ...)` / `UnhookWindowsHookEx(...)` directly on the active Win32 `winit` UI event-loop thread when focused/connected (matching `mstsc.exe` / `wfreerdp.exe` hook pump semantics cleanly, with multi-session ownership guard).
  - Normalized generic virtual modifier keys (`VK_SHIFT`, `VK_CONTROL`, `VK_MENU`), synced pre-held external modifier state (`LLKHF_ALTDOWN` / `GetAsyncKeyState`) before evaluating combos (`Alt+Tab`, `Ctrl+Alt+End`, etc.), and added `MapVirtualKeyW(MAPVK_VK_TO_VSC_EX)` fallback when `kb.scanCode == 0`.
  - Added lock-free atomic hook counters (`calls`, `fwd`, `sys`, `fg_miss`, `lock_miss`, `pass`) and explicit disarm reasons (`viewport_unfocused`, `connection_info`, `other_widget`, `non_connected`, `minimize`, `disconnect`, `drop`, `fg_mismatch`) logged to `%APPDATA%\RustRDP\session.log` on transition with zero overhead inside `ll_keyboard_proc`.

## [0.18.1] - 2026-12-09

### Fixed
- **Keyboard Hook Focus Gating (`src/session_window.rs`)**:
  - Removed `ctx.wants_keyboard_input()` from `sync_keyboard_capture()` — because the remote desktop canvas requests egui focus on hover/click (`response.request_focus()`), `wants_keyboard_input()` was returning `true` on every frame and immediately disarming `WH_KEYBOARD_LL`. Connected sessions now remain armed whenever the session window is active and no popover/external text input holds focus.
  - Decoupled mouse wheel forwarding (`wheel_active`) from `!self.hook_capturing_all` in `forward_input_events()` so scrolling continues working cleanly while the low-level hook owns keyboard combos, and ensured `render_deferred_contents()` and `render_embedded_session()` disarm the hook across all non-connected states (`CertificatePrompt`, `Reconnecting`, `Failed`).
- **Low-Level Hook Fast Path & Transition Telemetry (`src/keyboard_hook.rs`, `Cargo.toml`)**:
  - Added lock-free atomic fast paths (`ACTIVE_HWND`, `ACTIVE_SESSION_ID`, `ACTIVE_CAPTURE_OS`) in `sync_capture_target()` / `clear_capture_target()` to eliminate 60 FPS mutex contention with `ll_keyboard_proc`, passed `GetModuleHandleW(null)` to `SetWindowsHookExW`, and added one-shot install/arm/disarm milestone entries to `session.log`.

## [0.18.0] - 2026-12-09

### Added
- **Native Win32 Low-Level Keyboard Hook (`WH_KEYBOARD_LL`) & System Key Combinations (`src/keyboard_hook.rs`, `src/config.rs`, `src/rdp_file.rs`, `src/gui.rs`, `src/session_window.rs`)**:
  - Installed a dedicated low-level Windows keyboard hook thread (`WH_KEYBOARD_LL`) forwarding OS-intercepted combinations directly to the active remote desktop via XT Set-1 scancodes (`Alt+Tab`, `Alt+Shift+Tab`, `Alt+Esc`, `Alt+Space`, `Alt+F4`, `Win` / `Win+*`, `Ctrl+Esc`, `Ctrl+Shift+Esc`, `PrintScreen`, `Pause/Break`, `Apps/Menu`, `Right Alt`/`AltGr`, `Right Ctrl`, `Right Shift`, `NumLock`, and lock-key LED synchronization via `GetKeyState` on activation).
  - Normalized Win32 `LLKHF_EXTENDED` hardware quirks (`RShift` `0x36`, `NumLock` `0x45`), automatically released all held remote keys cleanly (`release_all`) whenever focus leaves the session window, a popover opens, or the window minimizes/disconnects, and disabled duplicate `egui` key forwarding while the hook is active.
  - Added **`Ctrl+Alt+End` → Remote `Ctrl+Alt+Del` (`SAS`)** translation across every keyboard mode (including `HookKeyTracker` and non-hook fallback), **`Ctrl+Alt+Pause` / `Ctrl+Alt+F`** local fullscreen toggle, and a **Send `Ctrl+Alt+Del`** action button inside the Connection Quality popover.
  - Added per-profile `KeyboardHookMode` (`On the remote computer`, `Only when using the full screen`, `On this computer`) in Profile Editor → **Local resources**, with full `.rdp` `keyboardhook:i:<0|1|2>` import/export support.
  - Moved the hero banner entry from `[Unreleased]` into `0.18.0` and expanded [input.rs](src/input.rs) fallback key mappings (`F13–F20`, `release_all`).
- **README Hero Banner (`assets/banner.jpg`, `README.md`)**: Added the `RustRDP` banner artwork to the top of the GitHub README.

## [0.17.0] - 2026-12-07

### Added
- **`[MS-RDPEGFX]` Adaptive Graphics Pipeline (`src/egfx.rs`, `src/h264_mf.rs`, `src/clearcodec.rs`, `src/connector.rs`)**:
  - Added `RdpGfxDvc` (`"Microsoft::Windows::RDS::Graphics"`) advertising `RDPGFX_CAPVERSION_81` (`AVC420_ENABLED | SMALL_CACHE | THINCLIENT`) and `RDPGFX_CAPVERSION_8`, handling ZGFX decompression, surface/cache lifecycle, `SOLIDFILL`, `SURFACETOSURFACE`, `UNCOMPRESSED`, `PLANAR`, `CAVIDEO` (RFX), `CLEARCODEC`, and H.264 `AVC420`, with immediate `RDPGFX_FRAME_ACKNOWLEDGE_PDU` flow control so Windows hosts dynamically adjust H.264 quantization and bitrate to sustain steady high frame rates over constrained links.
  - Added `MfH264Decoder` (`src/h264_mf.rs`) wrapping Windows Media Foundation `CLSID_CMSH264DecoderMFT` with `CODECAPI_AVLowLatencyMode = VT_UI4(1)` and dynamic `MF_E_TRANSFORM_STREAM_CHANGE` handling + bounds-clamped NV12-to-RGBA32 conversion.
  - Added pure-Rust `ClearCodecContext` (`src/clearcodec.rs`) supporting glyph cache storage/hits, residual RLE segments, V-bar / short V-bar band caches, and Raw/RLEX/NSCodec subcodecs for sharp text and UI elements.
  - Added handshake-only `GfxHandshakeStream` (`src/connector.rs`) setting `ClientEarlyCapabilityFlags::SUPPORT_DYN_VC_GFX_PROTOCOL` (`0x0100`) on outgoing MCS `ConnectInitial` (with zero post-handshake overhead) and exposed an **Adaptive Graphics Pipeline (H.264 / RDPGFX)** toggle in `ExperienceConfig` (`src/config.rs`, `src/gui.rs`).
- **Dynamic Bandwidth Audio (`src/audio.rs`)**:
  - Added pure-Rust **IMA/DVI ADPCM (`0x0011`)** and **Microsoft ADPCM (`0x0002`)** decoders alongside uncompressed PCM/IEEE Float (`4x–8x` audio bandwidth savings over ~1.4 Mbps raw PCM), switched `SNDC_QUALITYMODE` to **`DYNAMIC_QUALITY_MODE` (`0x0000`)**, logged offered audio format tags once per session, and dynamically updated audio codec telemetry when the server switches formats mid-session.
- **EGFX Telemetry & Immediate DVC Ack Flushing (`src/telemetry.rs`, `src/session.rs`)**:
  - Tracked EGFX frames and decode latency inside `SessionTelemetry` so `Perf (5s)` reports live EGFX FPS/decode ms in `session.log`, and flushed non-FastPath DVC replies (`FRAMEACKNOWLEDGE`, `ECHO`, `SNDC_WAVECONFIRM`) immediately without waiting for buffered batches.

### Fixed
- **Media Foundation COM Teardown Order (`src/h264_mf.rs`)**:
  - Stored `IMFTransform` inside `ManuallyDrop` and explicitly released the COM interface prior to calling `MFShutdown()` and `CoUninitialize()` in `Drop`, preventing access violations during decoder cleanup.

## [0.16.1] - 2026-12-07

### Added
- **`ECHO` DVC (`[MS-RDPEECO]`) & 5-Second Performance Telemetry (`src/dvc.rs`, `src/connector.rs`, `src/session.rs`)**:
  - Registered `EchoDvc` on `RdpDvcManager` so Windows hosts measure real RTT over DVC instead of falling back to conservative bandwidth throttling.
  - Added rolling 5-second FPS, PDU count, KB/s bandwidth, and average decode time logging (`Perf (5s): ...`) in `%APPDATA%\RustRDP\session.log`.

### Fixed
- **Unlock True 32-Bit RemoteFX Video Mode (`src/connector.rs`, `src/config.rs`, `src/gui.rs`)**:
  - Identified from `session.log` (`First active graphics codec observed: RLE 16-bit`) that Windows rejects RemoteFX whenever a profile uses 16-bit color (`Modem` preset) or disables `PerformanceFlags::ENABLE_DESKTOP_COMPOSITION`.
  - Updated `build_connector_config` to enforce 32-bit color depth (`WANT_32_BPP_SESSION`) and `PerformanceFlags::ENABLE_DESKTOP_COMPOSITION` whenever RemoteFX is enabled, switched `RfxICap` to Video Mode (`RfxICapFlags::empty()`, `0x00`), and updated `BandwidthPreset` defaults so presets never silently force 16-bit `RLE` downgrades.
- **Protect Primary Audio DVC from Lossy Alias Overwrite (`src/dvc.rs`)**:
  - Guarded `RdpDvcManager::handle_create_req` so opening `AUDIO_PLAYBACK_LOSSY_DVC` is rejected (`CreationStatus::NO_LISTENER`) whenever `AUDIO_PLAYBACK_DVC` is already active, preventing its channel ID from being overwritten.

## [0.16.0] - 2026-12-07

### Added
- **Custom `[MS-RDPEDYC]` V2 Dynamic Channel Manager (`src/dvc.rs`)**:
  - Negotiates `CapsVersion::V2` (`0x0002`) priority classes so modern Windows 10/11 and Server 2016+ hosts open `AUDIO_PLAYBACK_DVC` and `AUDIO_PLAYBACK_LOSSY_DVC`, handles compressed ZGFX DVC PDUs (`0x06`/`0x07`), and routes display resize (`DISP`) cleanly.
- **Live Session Telemetry & Milestone Logging (`src/telemetry.rs`, `src/session_window.rs`)**:
  - Tracks live detected graphics codec (`RemoteFX`, `Surface 32-bit`, `RDP6 32-bit`, `RLE 16-bit`, `Raw Bitmap`) and live audio playback status (`Waiting for host`, `Active · DVC 48 kHz (pkts)`) inside the Connection Quality popover and toolbar tooltip, plus privacy-safe milestone logs in `%APPDATA%\RustRDP\session.log`.
- **16-bit Color RemoteFX Hint (`src/gui.rs`)**:
  - Displays a quiet inline hint in the Profile Editor Experience tab when `High Color (16 bit)` is paired with `RemoteFX`, since Windows disables RemoteFX at 16-bit color.

### Fixed
- **Windows Remote Audio Initialization (`src/connector.rs`, `src/dvc.rs`, `src/audio.rs`)**:
  - Registered a zero-drive companion `Rdpdr` (`NoopRdpdrBackend`) whenever `AudioMode::PlayLocal` is enabled without drive redirection, satisfying `[MS-RDPEFS]` / Windows `UmRdpService` static `rdpsnd` startup prerequisites.
  - Added `DYNVC_CAPS_VERSION2` negotiation + `AUDIO_PLAYBACK_LOSSY_DVC` aliasing, set realistic `client_build: 19045`, and added `WAVE_FORMAT_IEEE_FLOAT` (`0x0003` / `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT`) -> 16-bit PCM conversion in `src/audio.rs`.
- **Eliminated Strip-by-Strip Video Stutter (`src/connector.rs`, `src/session.rs`, `src/renderer.rs`)**:
  - Advertised full Windows RemoteFX capabilities (`CaptureFlags::CARDP_CAPS_CAPTURE_NON_CAC`, `RfxICapFlags::CODEC_MODE`, `EntropyBits::Rlgr3` + `EntropyBits::Rlgr1`) and tuned TCP socket buffers (`2 MB` recv / `512 KB` send, `TCP_NODELAY`) in `src/connector.rs`.
  - Upgraded `src/session.rs` to drain up to 64 already-buffered PDUs per wakeup, skip empty `ResponseFrame` writes, coalesce `FrameMarker(Begin..End)` strips atomically into one full-frame update per frame (with a 4 ms micro-batch window for unframed BitmapUpdate strips), and coalesce writes per burst.
  - Replaced `SharedFramebuffer::take_pending_upload` scratch-buffer copying with single-pass `take_pending_color_image` directly into `egui::ColorImage` (`src/renderer.rs`, `src/session_window.rs`).

## [0.15.1] - 2026-12-07

### Fixed
- **Spec-Compliant MS-RDPEA Audio Engine & `AUDIO_PLAYBACK_DVC` (`src/audio.rs`, `src/connector.rs`, `src/config.rs`)**:
  - Replaced `ironrdp-rdpsnd`'s buggy PDU decoder/encoder with a self-contained `[MS-RDPEA]` engine (`RdpsndEngine`):
    - Echoes the exact raw `SNDC_TRAINING` `wPackSize` in `SNDC_TRAININGCONFIRM` (fixes Windows RDPSND rejecting training due to `wPackSize - 8`).
    - Properly parses two-packet legacy `SNDC_WAVE` (`WaveInfo` + continuation stream) as well as `SNDC_WAVE2`, `wVersion >= 9` format lists (clamped safely to `<= 8`), and `WAVE_FORMAT_EXTENSIBLE` PCM (`KSDATAFORMAT_SUBTYPE_PCM`).
  - Registered **`AUDIO_PLAYBACK_DVC`** on `DRDYNVC` alongside static `rdpsnd` (sharing one `Arc<AudioPlayer>` Win32 `waveOut` worker) so modern Windows 10/11 and Server hosts stream audio reliably over whichever transport they select.
  - Added lightweight milestone diagnostics in `%APPDATA%\RustRDP\audio.log` (reset per session, zero per-packet overhead) and changed `LocalResourcesConfig::default().audio_mode` to `PlayLocal`.

## [0.15.0] - 2026-12-07

### Fixed
- **Remote Audio Playback (`RDPSND` → Windows `waveOut`) (`src/audio.rs`, `src/connector.rs`, `Cargo.toml`)**:
  - Replaced `NoopRdpsndBackend` (which previously caused Windows to show `Remote Audio` as the output device while silently discarding all sound packets) with a complete pure-Rust `WinAudioRdpsndChannel` implementation backed by Win32 `winmm` `waveOut` (`Win32_Media_Audio`).
  - Added deterministic PCM format negotiation (`select_supported_pcm_formats`) prioritizing 16-bit stereo `48 kHz` / `44.1 kHz` PCM instead of `HashSet`-randomized format ordering, plus both `Wave2` (>= v8) and legacy two-part `WaveInfo` + data stream support, `Volume` control (`waveOutSetVolume`), and an anti-drift ~500 ms queue cap on a dedicated non-blocking `"rdpsnd-audio"` OS playback thread.

## [0.14.2] - 2026-12-07

### Fixed
- **Borderless Fullscreen Startup Settle (`src/session_window.rs`)**:
  - Kept `ActiveSessionWindow::build_viewport_builder` immutable across frames so parent `ROOT` repaints never patch or overwrite an active fullscreen transition.
  - Added `FullscreenSettle` verification loop (`process_pending_fullscreen`) that sends `Maximized(false)` + `Decorations(false)` + target `OuterPosition`/`InnerSize` and re-verifies up to 5 times (~250 ms) until Win32 strips `WS_CAPTION`/`WS_THICKFRAME`, ensuring fullscreen starts truly full without needing a windowed-mode toggle.
- **Disconnect Window Closing (`src/gui.rs`, `src/session_window.rs`)**:
  - Fixed GPU session windows remaining open on a black screen until minimized after clicking Disconnect/Close: removed `ctx.send_viewport_cmd_to(g.viewport_id, ...)` from `ViewportId::ROOT` (which re-inserted the closing viewport into `ROOT`'s `viewport_output` and blocked `eframe::remove_viewports_not_in` from destroying the native OS window) and hid the closing child viewport immediately via `Visible(false)` while requesting a `ROOT` repaint.
- **Authentication & Network Error Handling (`src/error.rs`, `src/connector.rs`, `src/session_window.rs`, `src/gui.rs`)**:
  - Added 10s TCP connect timeout and 20s per-phase RDP/TLS/CredSSP handshake timeouts (`RdpClientError::Timeout`) so unreachable or firewalled hosts fail promptly instead of hanging indefinitely.
  - Added `classify_connection_error` and full `std::error::Error::source()` chain inspection (`format_error_chain`) to distinguish wrong credentials / locked / expired / disabled / CredSSP abrupt-EOF errors (`ConnectionErrorCategory::Authentication`) from DNS, refused, timeout, reset, and unreachable errors (`ConnectionErrorCategory::Network`) — preventing pointless auto-reconnect loops on bad passwords.
  - Added inline **Username** + **Password** re-entry (`Try again` / `Close`) on authentication failure, inline **Retry** / **Close** on network/TLS/protocol errors, expandable **Technical details**, and inline validation in the Connect password modal.

## [0.14.1] - 2026-12-07

### Fixed
- **Prevent `Surface::configure` PresentMode Validation Panic (`src/graphics.rs`, `src/gui.rs`, `src/main.rs`)**:
  - Added `PresentModePreference::resolve_for_wgpu_backend` so DirectX 12 (whose DXGI swapchains only support `[Fifo, Immediate]`) and OpenGL ES automatically map `Mailbox` (and unsupported `Immediate`) safely to `wgpu::PresentMode::AutoNoVsync` with an informative notice instead of crashing on `Surface::configure`.
  - Wrapped `eframe::run_native` in `panic::catch_unwind` with automatic safe recovery: if a specific Vulkan/OpenGL driver rejects a requested present mode or panics during surface creation, RustRDP automatically recovers with `Auto · No VSync` (or CPU Direct GDI) instead of crash-looping.

## [0.14.0] - 2026-12-07

### Added
- **Selectable Graphics Backends & Present/VSync Modes (`Cargo.toml`, `src/graphics.rs`, `src/storage.rs`, `src/gui.rs`, `src/session_window.rs`)**:
  - Enabled all native Windows rendering engines inside the single standalone binary:
    - **Auto (recommended)** — automatic hardware DX12/Vulkan probe with seamless CPU Direct GDI fallback.
    - **DirectX 12 (`wgpu`)** — hardware DirectX 12.
    - **Vulkan (`wgpu`)** — native Vulkan hardware GPU.
    - **OpenGL (`glow`)** — direct native OpenGL (`eframe::Renderer::Glow`, bypassing `wgpu` layers for lightweight partial texture updates).
    - **OpenGL ES (`wgpu`)** — OpenGL / ANGLE backend via `wgpu`.
    - **DirectX 12 WARP** — Microsoft WARP DX12 software GPU adapter.
    - **CPU Direct GDI (`BitBlt`)** — pure-Rust zero-copy `softbuffer` Win32 GDI fast-path with dirty-rectangle presentation.
  - Added a **Rendering backend** ComboBox and **Present / VSync** ComboBox (`Auto · No VSync`, `Immediate`, `Mailbox`, `VSync · FIFO`) at the top of **Settings**, persisted in `profiles.json` with a one-click **Apply & restart** button and a live **Detected GPU adapters** list (with **Rescan**).
  - Automatic safe fallback: if a user-selected GPU mode fails to initialize on the host (or inside a GPU-less RDP session), RustRDP automatically falls back to CPU Direct GDI with a clear startup banner notice so the user can never be locked out.
  - Added the active **Renderer** name to the in-session **Connection quality** popover for effortless side-by-side comparison while testing modes.

## [0.13.1] - 2026-12-07

### Fixed
- **Disconnect & Deferred Viewport Lifecycle (`src/gui.rs`, `src/session.rs`, `src/session_window.rs`)**:
  - Fixed session Disconnect / Close buttons (and Cancel / Trust Certificate / Reconnect buttons) failing to close or wake the parent Devices gallery in GPU (`show_viewport_deferred`) mode — calling `parent_ctx.request_repaint()` inside a deferred child viewport only repainted the child viewport rather than `ViewportId::ROOT`. Now explicitly wakes `ViewportId::ROOT`, sends `ViewportCommand::Close` immediately, and keeps child viewports intact across certificate trust & reconnect retries.
  - Added explicit `SessionCommand::Disconnect` with immediate graceful RDP shutdown in `src/session.rs` and wired it across all session close/disconnect paths (fullscreen bar close, windowed toolbar close, OS window close, and gallery card Disconnect action).
  - Changed the fullscreen connection bar layer from `Order::Tooltip` to `Order::Foreground` so button interactions and hover tooltips work reliably above the remote desktop canvas.
  - Added `SharedFramebuffer::restore_dst_region_xrgb` (`src/renderer.rs`) and dynamic `overlay_rect_pts` tracking (`src/software_host.rs`) so floating connection bars, hover tooltips, and the Connection Quality popover never clip, ghost, or accumulate drop-shadow darkening in direct-blit CPU GDI mode, plus full-blit refresh after restoring from Minimize.

### Changed
- **Native Windows RDP Icon-Only Top Connection Bar (`src/artwork.rs`, `src/session_window.rs`, `src/connector.rs`)**:
  - Replaced text buttons on both the fullscreen floating connection bar and windowed session top toolbar with crisp uniform 1.5px vector icon buttons (`28×24` Fluent 2 controls with tooltips and native Windows 11 `#C42B1C` red Close hover):
    - **Fullscreen bar**: Pin (upright filled accent when pinned, tilted outlined when unpinned), 4-bar Connection Quality signal icon, centered host address, Minimize, Restore Down, and Close/Disconnect.
    - **Windowed toolbar**: 4-bar Connection Quality signal icon, host address + tabular stats, Fit/1:1 scaling icon, Fullscreen expand icon, Minimize, and Close/Disconnect.
  - Added real TCP handshake latency measurement (`connect_rtt_ms` in `src/connector.rs`) driving the 4-bar signal meter and a clickable **Connection quality** popover showing quality rating, measured latency, host, resolution, live FPS, codec, and TLS/NLA security mode.

## [0.13.0] - 2026-12-07

### Changed
- **Direct Zero-Copy Win32 GDI Fast-Path (`src/software_host.rs`, `src/renderer.rs`)**:
  - Replaced `egui_software_backend`'s default runner (which allocated a fresh 8.3 MB `CachedPrimitive` and ran single-threaded float UV rasterization + full-screen `BitBlt` on every dirty-rect update) with a custom `winit` + `softbuffer` host.
  - Added `SharedFramebuffer::blit_to_xrgb` (1:1 auto-vectorized fast path + 16.16 fixed-point integer scaled path) writing dirty rectangles straight into the Win32 `softbuffer` DIB and presenting ONLY changed pixels via `present_with_damage` (`Gdi::BitBlt`), eliminating ~95% of CPU rendering overhead inside GPU-less Windows RDP sessions.
- **Low-Latency GPU Rendering (`src/graphics.rs`, `src/session_window.rs`, `src/gui.rs`)**:
  - Switched independent GPU RDP session windows from `show_viewport_immediate` to **`show_viewport_deferred`** so incoming RDP frames render solely on the child OS window's DX12 swapchain without triggering a parent Devices gallery window repaint or double VSync stall.
  - Configured `wgpu` with `PresentMode::AutoNoVsync` and `desired_maximum_frame_latency: Some(1)` (eliminating 2–3 frames of swapchain queue lag while remaining tear-free under Windows DWM).
  - Switched `ColorImage::from_rgba_unmultiplied` to `ColorImage::from_rgba_premultiplied` for opaque RDP frames (removing unnecessary per-pixel sRGB/alpha CPU math).

## [0.12.1] - 2026-12-07

### Fixed
- **Remote Explorer Copy Progress UI & Faster File Streaming** (`src/clipboard.rs`): set the Win32 `FD_PROGRESSUI` (`0x00004000`) flag on every encoded `FileDescriptor` so remote Windows Explorer displays the native file copy progress dialog (`Copying X items... Y%`), cached the active open `File` handle across sequential `FileContentsRequest` chunks, and bumped chunk sizes (`512 KiB` download / `8 MiB` upload cap).
- **Major Session Responsiveness & CPU-Mode Performance Improvements** (`Cargo.toml`, `src/gui.rs`, `src/session.rs`, `src/session_window.rs`):
  - Fixed missed/delayed frame repaints in CPU GDI mode (`notify_redraw` now calls `request_repaint()` on `ViewportId::ROOT` when `embed_viewports()` is active instead of targeting an unmapped child viewport ID).
  - Enabled multi-core `rayon` parallel tile rasterization in `egui_software_backend` and switched software/fullscreen/1:1 texture sampling to `TextureOptions::NEAREST` (eliminating expensive per-pixel CPU bilinear filtering).
  - Coalesced immediately queued input commands into single FastPath TCP batches in `src/session.rs`.

## [0.12.0] - 2026-12-07

### Added
- **Bidirectional File & Folder Clipboard Copy/Paste (`CLIPRDR`)** (`src/clipboard.rs`, `src/session.rs`):
  - Advertises `STREAM_FILECLIP_ENABLED`, `FILECLIP_NO_FILE_PATHS`, and `HUGE_FILE_SUPPORT_ENABLED`.
  - **Local → Remote**: Reads Win32 `CF_HDROP` (`DROPFILES`), recursively builds `FileGroupDescriptorW` (`PackedFileList`), and streams file sizes/data chunks in response to remote `FileContentsRequest` PDUs.
  - **Remote → Local**: Detects remote `FileGroupDescriptorW`, downloads files/folders in 256 KiB `FileContentsRequest` chunks into a sanitized `%TEMP%\RustRDP_Clip\` staging directory (rejecting path traversal), and writes a native Win32 `CF_HDROP` payload to the local clipboard so `Ctrl+V` pastes directly in local Explorer.

## [0.11.4] - 2026-12-07

### Fixed
- Fixed keyboard combinations (`Ctrl+C`, `Ctrl+V`, `Ctrl+X`, `Ctrl+A`, `Ctrl+Z`, `Alt+F4`, `Shift+Tab`, etc.) and clipboard shortcuts not forwarding to the remote PC:
  - Explicitly forwarded `egui::Event::Copy`, `Event::Paste`, and `Event::Cut` (which `egui-winit` intercepts instead of emitting `Event::Key`) as native `Ctrl+C`, `Ctrl+V`, and `Ctrl+X` scancode chords.
  - Added immediate `SessionCommand::SyncClipboardNow` flush right before `Ctrl+V` so freshly copied local text is announced over `CLIPRDR` before the remote paste executes.
  - Synced `Shift`, `Ctrl`, and `Alt` modifier scancodes **before** each key event (and used `physical_key.unwrap_or(key)` so shortcuts work across non-US keyboard layouts too), enabled natural key repeat, and disabled `egui` keyboard zoom (`Ctrl+=`/`Ctrl+-`/`Ctrl+0`).

## [0.11.3] - 2026-12-07

### Fixed
- Replaced `ironrdp-cliprdr-native` (`WinClipboard`) with a dedicated pure-Rust `DirectCliprdrBackend` in `src/clipboard.rs` using Win32 `GetClipboardSequenceNumber` + `CF_UNICODETEXT`:
  - Fixes `CLIPRDR` stalling in `Initialization` when the local clipboard is empty at connect time (always answers `MonitorReady` with a valid format list so `CliprdrState::Ready` is guaranteed).
  - Fixes Local → Remote clipboard updates being silently dropped by `ironrdp-cliprdr-native`'s hidden-window `window_is_active` bug.
  - Fixes Remote → Local paste failures and nested-RDP `WM_RENDERFORMAT` deadlocks by eagerly fetching remote text on `FormatList` and writing directly to the Windows clipboard with retry.

## [0.11.2] - 2026-12-07

### Fixed
- Fixed borderless fullscreen mode in both GPU (`eframe`) and CPU GDI (`egui_software_backend`) modes:
  - Replaced the clipped `egui::Area` fullscreen container in embedded mode with a dedicated full-viewport `CentralPanel` (pausing `render_gallery_shell` while an embedded session is fullscreen so the remote desktop fills 100% of the screen edge-to-edge without interference).
  - Added a one-frame `OuterPosition` + `InnerSize` re-snap after `Decorations(false)` so Windows finishes stripping `WS_CAPTION`/`WS_THICKFRAME` and cleanly covers the taskbar, plus safe default windowed bounds on exit.

## [0.11.1] - 2026-12-06

### Fixed
- Fixed **Verify server certificate** (and Connecting / Reconnecting / Error) dialog cards stretching vertically and overflowing horizontally: replaced `ui.centered_and_justified` with compact `Align2::CENTER_CENTER` cards (`.auto_sized()` in embedded mode) and split 32-byte SHA-256 fingerprints into two balanced 16-byte lines so buttons sit directly below the fingerprint box.

## [0.11.0] - 2026-12-06

### Added
- **TLS Server Certificate Verification (TOFU)** (`src/tls.rs`, `src/connector.rs`, `src/session_window.rs`): computes the server's SubjectPublicKeyInfo SHA-256 fingerprint before sending any CredSSP/NLA credentials, displays a Windows 11 Fluent 2 **Verify server certificate** (or **Server certificate changed** warning) prompt, and persists trusted fingerprints per PC profile in `profiles.json` with a **Forget** button in the PC Editor.
- **Automatic Reconnect** (`src/session_window.rs`, `src/gui.rs`): detects unexpected network drops on established sessions and automatically retries up to 5 times with exponential backoff (`2s`, `4s`, `8s`, `12s`, `16s`), displaying a live countdown with **Reconnect now** and **Cancel** actions.
- **`.rdp` File Import & Export** (`src/rdp_file.rs`): supports importing UTF-8 and UTF-16LE Windows `.rdp` files via the **Import .rdp** modal or OS drag-and-drop onto the gallery window, and exporting any PC card to `Documents\RustRDP\<name>.rdp` (excluding passwords).
- **Display Scaling Toggle & Live Connection Quality HUD**: added **Fit / 1:1** (scrollable native pixels) toggle and live rolling **FPS + codec** telemetry (`1920×1080 · 24 fps · RemoteFX`) in the session window toolbar.
- **Recent PCs Sorting**: tracks `last_connected_at` timestamps per profile and cycles gallery sorting across **A–Z**, **Z–A**, and **Recent**.

### Changed
- Trimmed Windows `wgpu` features in `Cargo.toml` to DirectX 12 only (`[target.'cfg(windows)'.dependencies] wgpu = { features = ["dx12"] }`), removing unused Vulkan/OpenGL/Metal drivers and eliminating the `opengl32.dll` PE import (shrinking `RustRDP.exe` from `20.95 MB` to `19.51 MB`).

## [0.10.0] - 2026-12-06

### Added
- Dedicated `src/graphics.rs` multi-tier graphics backend selector that probes `wgpu` (DirectX 12 / Vulkan / WARP) before event-loop creation and automatically falls back to a **pure-Rust CPU GDI software rasterizer** (`egui_software_backend` + `softbuffer`) when no compatible GPU or DX12 WARP adapter is exposed (such as inside Windows RDP sessions, servers, and headless VMs).
- Win32 Remote Desktop session detection (`GetSystemMetrics(SM_REMOTESESSION)`) to restrict `wgpu` probing inside RDP sessions to DirectX 12 only (preventing false-positive Vulkan/GL presentation failures) plus a one-shot self-healing relaunch safety net (`RUSTRDP_RENDERER=software`).
- Embedded viewport rendering path in `src/session_window.rs` (`ViewportClass::Embedded`) so active RDP sessions render seamlessly with full-screen support even when running on the single-window CPU GDI software renderer.
- Live **Graphics renderer** card in the Settings view displaying the active backend (`DirectX 12`, `WARP software`, or `CPU software · GDI`) and `RUSTRDP_RENDERER=auto|wgpu|software` environment variable override.

### Fixed
- Fixed `WGPU error: Failed to create wgpu adapter, no suitable adapter found: No compatible graphics adapter (including WARP software renderer) found` when launching `RustRDP.exe` inside a Windows RDP session where `wgpu-hal` filters out the headless `Microsoft Basic Render Driver`.
- Upgraded `eframe` from `0.31` to `0.33.3` (`wgpu 27.0.1`) with explicit native backends (`dx12`, `vulkan`, `gles`, `metal`) and replaced deprecated `popup_below_widget` / `toggle_popup` calls with `egui::Popup::menu`.

## [0.9.0] - 2026-12-06

### Added
- Generated custom Windows 11 Fluent 2 app icon (`assets/icon_256.png` and multi-resolution `assets/RustRDP.ico`).
- Embedded `RustRDP.ico` and Windows PE version metadata into `RustRDP.exe` via `build.rs` + `winresource`, and embedded `icon_256.png` into all native `egui` viewports (main window and separate RDP session windows).

### Changed
- Renamed application, binary target (`RustRDP.exe`), window titles, CLI metadata, and config directory (`%APPDATA%\RustRDP\profiles.json`, with automatic migration from legacy `rust-rdp-client`) to **RustRDP**.

## [0.8.1] - 2026-12-06

### Fixed
- Eliminated `VCRUNTIME140.dll` / VC++ Redistributable dependency by statically linking the MSVC C runtime (`.cargo/config.toml` -> `-C target-feature=+crt-static`).
- Switched `eframe` from `glow` (OpenGL 2.0+) to `wgpu` (DirectX 12 + automatic Windows WARP software renderer fallback via `native_adapter_selector`) so the standalone `.exe` launches reliably on any Windows PC, VM, or nested RDP session without hardware OpenGL drivers.
- Added a native Win32 `MessageBoxW` error dialog and `%APPDATA%\rust-rdp-client\last_error.log` crash logger so startup errors or panics never fail silently under `windows_subsystem = "windows"`.

## [0.8.0] - 2026-12-06

### Added
- Configured `[profile.release]` (`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`, `panic = "abort"`) to produce a compact (~11.4 MB) standalone single-file release executable (`target/release/rust-rdp-client.exe`).
- Enabled **RemoteFX (`RLGR3`)**, **QOI**, and **QOIZ** bitmap codecs via `client_codecs_capabilities(&[])` (fixing an empty `BitmapCodecs` list that previously forced legacy uncompressed/RLE bitmaps).
- Added streaming compression toggles (`RemoteFX / QOI tile compression` and `Allow color subsampling`) in the Experience tab.
- Added zero-lag coalesced `SharedFramebuffer` (`renderer.rs`) that merges multiple dirty rectangles in-place between VSync intervals and uploads at most once per display refresh using a reusable scratch buffer.
- Set `[profile.dev.package.ironrdp-graphics]` and `[profile.dev.package.ironrdp-session]` to `opt-level = 3` for fast RemoteFX DWT / YCbCr-to-RGBA decoding even in debug builds.

## [0.7.0] - 2026-12-06

### Added
- Separate native OS RDP session windows (`session_window.rs` via `egui::Context::show_viewport_immediate`): launching a PC keeps the main Devices gallery open and supports multiple concurrent RDP session windows, live `Connected` card badges, and `Focus window` / `Disconnect` actions.
- Native Windows 11 Fluent 2 Dark theme (`theme.rs`): loads real system `Segoe UI` and `Cascadia Mono` fonts, uses Windows 11 dark mode native titlebars (`ThemePreference::Dark`), Fluent 2 Mica/Layer surfaces (`#18181A`, `#202022`, `#2B2B2E`), `#60CDFF` accent buttons/indicators, 4px control / 8px card radii, and Pivot-style underline tabs.

## [0.6.0] - 2026-12-06

### Added
- Windows-App-inspired Devices gallery UI (`Favorites`, `Devices`, `+ Add`, `Settings` left icon rail, search bar, A-Z/Z-A sorting, Grid/List view toggles, collapsible `Remote PCs` grid with procedural cobalt bloom cards, favorite stars, and `...` context menus).
- Multi-PC profile management (`storage.rs` -> `%APPDATA%\rust-rdp-client\profiles.json`, automatically migrating legacy `last_session.json`; passwords are never saved).
- Full multi-monitor RDP support (`monitors.rs`): Win32 `EnumDisplayMonitors` physical display enumeration, visual monitor arrangement preview, `Single` / `Use all monitors` / `Select specific monitors` modes, and MS-RDPEDISP `DisplayControlMonitorLayout` multi-monitor PDU transmission.
- `artwork.rs` module generating reusable procedural bloom card textures and crisp vector UI icons.

### Fixed
- Replaced exclusive `ViewportCommand::Fullscreen(true)` with **Borderless Windowed Fullscreen** (`Decorations(false)` + `OuterPosition` + `InnerSize` across selected monitor bounds) so switching to/from fullscreen never disturbs other open Windows RDP (`mstsc`) windows.

## [0.5.0] - 2026-12-06

### Added
- Native Windows clipboard redirection (`CLIPRDR` via `ironrdp-cliprdr-native`) in `clipboard.rs`.
- Cross-platform pure-Rust local folder/drive redirection (`RDPDR` + companion `RDPSND`) in `drive.rs` with sandboxed path resolution.
- Dynamic display resize (`DISP` / `DisplayControlClient`) and server `DeactivateAll` reactivation handling in `session.rs`.
- Windows-RDP-style tabbed launcher (`General`, `Display`, `Local resources`, `Experience`) with bandwidth presets (`Detect automatically`, `LAN`, `High-speed broadband`, `Low-speed broadband`, `Modem 56 Kbps`, `Custom`), individual desktop effect toggles, color depth (`32`/`24`/`16`-bit), and audio playback mode (`Play on this computer`, `Play on remote computer`, `Do not play`).

### Changed
- Switched to the local PC hardware cursor (`enable_server_pointer: false`, `pointer_software_rendering: false`) to eliminate remote cursor lag and mouse-triggered framebuffer redraws.
- Replaced full-screen framebuffer copies with dirty-rect partial GPU texture updates (`FrameUpdate::Partial` + `TextureHandle::set_partial`) and per-frame mouse move coalescing.
- Added `[profile.dev.package."*"] opt-level = 2` in `Cargo.toml` for fast bitmap decoding and UI rendering even in debug builds.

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
