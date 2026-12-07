use std::panic::{self, AssertUnwindSafe};

use eframe::egui::ViewportBuilder;
use eframe::egui_wgpu::{WgpuConfiguration, WgpuSetup, WgpuSetupExisting};
use eframe::glow::HasContext as _;
use eframe::wgpu;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::artwork::load_app_icon;
use crate::config::CliArgs;
use crate::error::{RdpClientError, Result};
use crate::gui::RdpClientApp;
use crate::storage;

const RENDERER_ENV: &str = "RUSTRDP_RENDERER";
const FALLBACK_RETRY_ENV: &str = "RUSTRDP_FALLBACK_RETRIED";
const FALLBACK_REASON_ENV: &str = "RUSTRDP_FALLBACK_REASON";
const PRESENT_FALLBACK_ENV: &str = "RUSTRDP_PRESENT_FALLBACK";

/// User- or environment-configurable rendering backend preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum RendererPreference {
    /// Probe the best available hardware GPU (DX12 / Vulkan) and automatically fall back
    /// to the pure-Rust CPU Direct GDI BitBlt renderer when no usable adapter exists.
    #[default]
    Auto,
    /// Native DirectX 12 via `wgpu` (hardware GPU).
    Dx12,
    /// DirectX 12 Microsoft WARP software GPU via `wgpu`.
    Dx12Warp,
    /// Native Vulkan via `wgpu`.
    Vulkan,
    /// Native OpenGL via `eframe::Renderer::Glow` (lightweight direct GL upload).
    OpenGlGlow,
    /// OpenGL / OpenGL ES via `wgpu`.
    OpenGlWgpu,
    /// Pure-Rust zero-copy CPU Direct Win32 GDI BitBlt (`softbuffer`, zero GPU/drivers required).
    Software,
}

impl RendererPreference {
    pub const ALL: &'static [Self] = &[
        Self::Auto,
        Self::Dx12,
        Self::Vulkan,
        Self::OpenGlGlow,
        Self::OpenGlWgpu,
        Self::Dx12Warp,
        Self::Software,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto (recommended)",
            Self::Dx12 => "DirectX 12 (wgpu)",
            Self::Dx12Warp => "DirectX 12 WARP (software GPU)",
            Self::Vulkan => "Vulkan (wgpu)",
            Self::OpenGlGlow => "OpenGL (glow)",
            Self::OpenGlWgpu => "OpenGL ES (wgpu)",
            Self::Software => "CPU Direct GDI (BitBlt)",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Auto => "Uses hardware DX12/Vulkan when available; falls back to CPU Direct GDI in GPU-less RDP sessions.",
            Self::Dx12 => "Hardware-accelerated DirectX 12 with independent deferred session windows.",
            Self::Dx12Warp => "DirectX 12 via Microsoft WARP software rasterizer (useful for testing DX12 without GPU drivers).",
            Self::Vulkan => "Hardware-accelerated Vulkan via wgpu (low driver overhead on NVIDIA/AMD/Intel).",
            Self::OpenGlGlow => "Direct native OpenGL via glow (skips wgpu layers; fast partial texture uploads).",
            Self::OpenGlWgpu => "OpenGL / OpenGL ES backend via wgpu.",
            Self::Software => "Zero-copy Win32 GDI BitBlt fast-path with dirty-rectangle presentation (best inside nested RDP).",
        }
    }

    pub fn uses_gpu_present_mode(self) -> bool {
        !matches!(self, Self::Software)
    }

    pub fn from_env_opt() -> Option<Self> {
        let raw = std::env::var(RENDERER_ENV).ok()?;
        if raw.trim().is_empty() {
            return None;
        }
        Some(Self::parse(Some(&raw)))
    }

    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("software" | "cpu" | "gdi" | "softbuffer") => Self::Software,
            Some("dx12" | "wgpu" | "gpu" | "hardware" | "d3d12") => Self::Dx12,
            Some("warp" | "dx12_warp" | "dx12-warp") => Self::Dx12Warp,
            Some("vulkan" | "vk") => Self::Vulkan,
            Some("opengl" | "gl" | "glow") => Self::OpenGlGlow,
            Some("gles" | "opengl_wgpu" | "wgpu_gl" | "wgpu-gl") => Self::OpenGlWgpu,
            _ => Self::Auto,
        }
    }
}

/// Swapchain presentation / VSync strategy for GPU rendering modes (`wgpu` and `glow`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PresentModePreference {
    /// Lowest latency tear-free under Windows DWM (`wgpu::PresentMode::AutoNoVsync` / `vsync: false`).
    #[default]
    AutoNoVsync,
    /// Uncapped immediate presentation (`wgpu::PresentMode::Immediate` / `vsync: false`).
    Immediate,
    /// Triple-buffered low-latency mailbox (`wgpu::PresentMode::Mailbox` / `vsync: true`).
    Mailbox,
    /// Classic FIFO VSync locked to monitor refresh (`wgpu::PresentMode::AutoVsync` / `vsync: true`).
    AutoVsync,
}

impl PresentModePreference {
    pub const ALL: &'static [Self] = &[
        Self::AutoNoVsync,
        Self::Immediate,
        Self::Mailbox,
        Self::AutoVsync,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::AutoNoVsync => "Auto · No VSync (lowest latency)",
            Self::Immediate => "Immediate (uncapped)",
            Self::Mailbox => "Mailbox (triple-buffered · Vulkan)",
            Self::AutoVsync => "VSync · FIFO (tear-free)",
        }
    }

    /// Resolves a safe `wgpu::PresentMode` for the concrete GPU backend so `Surface::configure`
    /// never panics with an unsupported present-mode validation error (for example, DirectX 12
    /// DXGI surfaces only advertise `[Fifo, Immediate]`, never `Mailbox`).
    ///
    /// Returns `(resolved_mode, optional_notice)`.
    pub fn resolve_for_wgpu_backend(
        self,
        backend: wgpu::Backend,
    ) -> (wgpu::PresentMode, Option<String>) {
        match (self, backend) {
            (Self::AutoNoVsync, _) => (wgpu::PresentMode::AutoNoVsync, None),
            (Self::AutoVsync, _) => (wgpu::PresentMode::AutoVsync, None),
            (Self::Immediate, wgpu::Backend::Gl) => (
                wgpu::PresentMode::AutoNoVsync,
                Some("Immediate is not guaranteed on OpenGL ES; using Auto · No VSync.".to_owned()),
            ),
            (Self::Immediate, wgpu::Backend::Dx12) => {
                // `AutoNoVsync` selects `Immediate` automatically on DX12 when supported
                // and falls back safely to `Fifo` on WARP / RDP surfaces.
                (wgpu::PresentMode::AutoNoVsync, None)
            }
            (Self::Immediate, _) => (wgpu::PresentMode::Immediate, None),
            (Self::Mailbox, wgpu::Backend::Vulkan | wgpu::Backend::Metal) => {
                (wgpu::PresentMode::Mailbox, None)
            }
            (Self::Mailbox, other) => (
                wgpu::PresentMode::AutoNoVsync,
                Some(format!(
                    "Mailbox present mode is not supported on {other:?} (only Vulkan); using Auto · No VSync."
                )),
            ),
        }
    }

    pub fn glow_vsync(self) -> bool {
        matches!(self, Self::Mailbox | Self::AutoVsync)
    }
}

/// Runtime startup details passed into `RdpClientApp` for Settings display and notices.
#[derive(Debug, Clone)]
pub struct RuntimeGraphicsInfo {
    pub active_backend_label: String,
    pub active_renderer_pref: RendererPreference,
    pub active_present_mode: PresentModePreference,
    pub detected_adapters: Vec<String>,
    pub startup_notice: Option<String>,
}

/// Returns `true` when running inside a Windows Remote Desktop Services (RDP) session.
pub fn is_windows_remote_session() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_REMOTESESSION};
        // SAFETY: `GetSystemMetrics` is a pure Win32 query taking a constant metric index.
        unsafe { GetSystemMetrics(SM_REMOTESESSION) != 0 }
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn adapter_priority(info: &wgpu::AdapterInfo) -> (u8, u8) {
    let device_rank = match info.device_type {
        wgpu::DeviceType::DiscreteGpu => 4,
        wgpu::DeviceType::IntegratedGpu => 3,
        wgpu::DeviceType::VirtualGpu => 2,
        wgpu::DeviceType::Cpu => 1,
        wgpu::DeviceType::Other => 0,
    };
    let backend_rank = match info.backend {
        wgpu::Backend::Dx12 | wgpu::Backend::Metal => 3,
        wgpu::Backend::Vulkan => 2,
        wgpu::Backend::Gl => 1,
        _ => 0,
    };
    (device_rank, backend_rank)
}

fn format_adapter_label(info: &wgpu::AdapterInfo) -> String {
    let backend = match info.backend {
        wgpu::Backend::Dx12 => "DirectX 12",
        wgpu::Backend::Vulkan => "Vulkan",
        wgpu::Backend::Metal => "Metal",
        wgpu::Backend::Gl => "OpenGL ES",
        other => return format!("{other:?} ({})", info.name),
    };
    let kind = match info.device_type {
        wgpu::DeviceType::Cpu => "WARP / Software",
        wgpu::DeviceType::VirtualGpu => "Virtual GPU",
        _ => "Hardware",
    };
    format!("{backend} · {kind} ({})", info.name)
}

fn build_device_descriptor(adapter: &wgpu::Adapter) -> wgpu::DeviceDescriptor<'static> {
    let info = adapter.get_info();
    let adapter_limits = adapter.limits();
    let mut required_limits = if info.backend == wgpu::Backend::Gl {
        wgpu::Limits::downlevel_webgl2_defaults()
    } else {
        wgpu::Limits::default()
    };
    // Support 4K/multi-monitor RDP framebuffers without exceeding adapter capabilities.
    required_limits.max_texture_dimension_2d = adapter_limits.max_texture_dimension_2d.min(8192);
    required_limits = required_limits.using_resolution(adapter_limits);

    wgpu::DeviceDescriptor {
        label: Some("RustRDP wgpu device"),
        required_features: wgpu::Features::default(),
        required_limits,
        ..Default::default()
    }
}

/// Safely enumerates available `wgpu` adapters on this machine for display in Settings.
pub fn list_detected_adapters() -> Vec<String> {
    if wgpu::Instance::enabled_backend_features().is_empty() {
        return Vec::new();
    }
    let remote_session = is_windows_remote_session();

    struct SuppressGuard;
    impl Drop for SuppressGuard {
        fn drop(&mut self) {
            crate::SUPPRESS_CRASH_DIALOG.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
    crate::SUPPRESS_CRASH_DIALOG.store(true, std::sync::atomic::Ordering::SeqCst);
    let _guard = SuppressGuard;

    let res = panic::catch_unwind(AssertUnwindSafe(move || {
        // Inside nested Windows RDP sessions, restrict enumeration to DX12 + Vulkan so
        // headless WGL/GL ICDs cannot hang or crash driver probing.
        let backends = if cfg!(windows) && remote_session {
            wgpu::Backends::DX12 | wgpu::Backends::VULKAN
        } else {
            wgpu::Backends::PRIMARY | wgpu::Backends::GL
        };
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends,
            flags: wgpu::InstanceFlags::from_build_config().with_env(),
            backend_options: wgpu::BackendOptions::from_env_or_default(),
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
        });
        let mut adapters = instance.enumerate_adapters(backends);
        adapters.sort_by_key(|a| std::cmp::Reverse(adapter_priority(&a.get_info())));

        let mut labels = Vec::new();
        for a in adapters {
            let lbl = format_adapter_label(&a.get_info());
            if !labels.contains(&lbl) {
                labels.push(lbl);
            }
        }
        labels
    }));

    res.unwrap_or_default()
}

/// Probes `wgpu` for a working adapter matching `preference` and verifies device creation
/// BEFORE creating any `winit::EventLoop` (which can only be created once per process on Windows).
fn probe_wgpu_setup(
    preference: RendererPreference,
    remote_session: bool,
) -> Option<(WgpuSetupExisting, String)> {
    if wgpu::Instance::enabled_backend_features().is_empty() {
        warn!("No wgpu backend features enabled; using CPU Direct GDI renderer");
        return None;
    }

    let (backends, force_software_warp) = match preference {
        RendererPreference::Auto => {
            if cfg!(windows) && remote_session {
                (wgpu::Backends::DX12, false)
            } else {
                (wgpu::Backends::PRIMARY, false)
            }
        }
        RendererPreference::Dx12 => (wgpu::Backends::DX12, false),
        RendererPreference::Dx12Warp => (wgpu::Backends::DX12, true),
        RendererPreference::Vulkan => (wgpu::Backends::VULKAN, false),
        RendererPreference::OpenGlWgpu => (wgpu::Backends::GL, false),
        RendererPreference::OpenGlGlow | RendererPreference::Software => return None,
    };

    struct SuppressGuard;
    impl Drop for SuppressGuard {
        fn drop(&mut self) {
            crate::SUPPRESS_CRASH_DIALOG.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
    crate::SUPPRESS_CRASH_DIALOG.store(true, std::sync::atomic::Ordering::SeqCst);
    let _guard = SuppressGuard;

    let result = panic::catch_unwind(AssertUnwindSafe(move || {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends,
            flags: wgpu::InstanceFlags::from_build_config().with_env(),
            backend_options: wgpu::BackendOptions::from_env_or_default(),
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
        });

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .ok()?;

        let mut candidates = if force_software_warp {
            let mut warp_list = Vec::new();
            if let Ok(fallback) = rt.block_on(instance.request_adapter(
                &wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::LowPower,
                    compatible_surface: None,
                    force_fallback_adapter: true,
                },
            )) {
                warp_list.push(fallback);
            }
            for a in instance.enumerate_adapters(backends) {
                if a.get_info().device_type == wgpu::DeviceType::Cpu {
                    warp_list.push(a);
                }
            }
            warp_list
        } else {
            let mut list = instance.enumerate_adapters(backends);
            if list.is_empty() && preference == RendererPreference::Auto {
                if let Ok(fallback) = rt.block_on(instance.request_adapter(
                    &wgpu::RequestAdapterOptions {
                        power_preference: wgpu::PowerPreference::LowPower,
                        compatible_surface: None,
                        force_fallback_adapter: true,
                    },
                )) {
                    list.push(fallback);
                }
            }
            list.sort_by_key(|a| std::cmp::Reverse(adapter_priority(&a.get_info())));
            list
        };

        if candidates.is_empty() {
            warn!(
                ?preference,
                remote_session,
                "No compatible wgpu graphics adapter found for requested mode"
            );
            return None;
        }

        for adapter in candidates.drain(..) {
            let info = adapter.get_info();
            let desc = build_device_descriptor(&adapter);
            match rt.block_on(adapter.request_device(&desc)) {
                Ok((device, queue)) => {
                    let label = format_adapter_label(&info);
                    info!(adapter = %label, ?preference, "Selected wgpu graphics backend");
                    return Some((
                        WgpuSetupExisting {
                            instance,
                            adapter,
                            device,
                            queue,
                        },
                        label,
                    ));
                }
                Err(err) => {
                    warn!(
                        adapter = %info.name,
                        backend = ?info.backend,
                        error = %err,
                        "wgpu adapter failed device creation; trying next candidate"
                    );
                }
            }
        }

        None
    }));

    match result {
        Ok(found) => found,
        Err(_) => {
            warn!("wgpu probe panicked inside graphics driver; falling back to CPU Direct GDI");
            None
        }
    }
}

fn main_viewport_builder() -> ViewportBuilder {
    ViewportBuilder::default()
        .with_title("RustRDP")
        .with_icon(load_app_icon())
        .with_inner_size([1120.0, 680.0])
        .with_min_inner_size([780.0, 520.0])
}

/// Relaunches `RustRDP.exe` cleanly so newly saved renderer / VSync settings take effect.
pub fn restart_current_process() -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let forwarded_args: Vec<_> = std::env::args_os().skip(1).collect();
    std::process::Command::new(exe)
        .args(forwarded_args)
        .env_remove(RENDERER_ENV)
        .env_remove(FALLBACK_RETRY_ENV)
        .env_remove(FALLBACK_REASON_ENV)
        .env_remove(PRESENT_FALLBACK_ENV)
        .spawn()?;
    Ok(())
}

/// Relaunches once on the same renderer with `AutoNoVsync` if a GPU driver rejects a requested
/// explicit present mode (such as `Mailbox` or `Immediate`) during `Surface::configure`.
fn try_relaunch_with_safe_present_mode(reason: &str) -> bool {
    if std::env::var_os(PRESENT_FALLBACK_ENV).is_some() {
        return false;
    }
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let forwarded_args: Vec<_> = std::env::args_os().skip(1).collect();
    match std::process::Command::new(exe)
        .args(forwarded_args)
        .env(PRESENT_FALLBACK_ENV, "1")
        .env(FALLBACK_REASON_ENV, reason)
        .spawn()
    {
        Ok(_) => true,
        Err(err) => {
            warn!(error = %err, "Failed to relaunch with safe present mode");
            false
        }
    }
}

fn extract_panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unexpected graphics panic".to_owned()
    }
}

/// Relaunches the current executable in pure CPU Direct GDI mode once if `eframe`
/// fails at window/swapchain creation time (since `winit` allows only one `EventLoop` per process).
fn try_relaunch_in_software_mode(reason: &str) -> bool {
    if std::env::var_os(FALLBACK_RETRY_ENV).is_some() {
        return false;
    }
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let forwarded_args: Vec<_> = std::env::args_os().skip(1).collect();
    match std::process::Command::new(exe)
        .args(forwarded_args)
        .env(RENDERER_ENV, "software")
        .env(FALLBACK_RETRY_ENV, "1")
        .env(FALLBACK_REASON_ENV, reason)
        .spawn()
    {
        Ok(_) => true,
        Err(err) => {
            warn!(error = %err, "Failed to relaunch RustRDP in CPU software mode");
            false
        }
    }
}

/// Launches the RustRDP GUI using the user's selected graphics backend (from `RUSTRDP_RENDERER`
/// or saved `profiles.json`) with automatic safe fallback to the pure-Rust CPU Direct GDI host.
pub fn run_gui_with_fallback(args: CliArgs) -> Result<()> {
    let saved_store = storage::load_profiles();
    let preference = RendererPreference::from_env_opt().unwrap_or(saved_store.renderer_preference);
    let present_mode = if std::env::var_os(PRESENT_FALLBACK_ENV).is_some() {
        PresentModePreference::AutoNoVsync
    } else {
        saved_store.present_mode
    };
    let remote_session = is_windows_remote_session();
    let detected_adapters = list_detected_adapters();
    let mut startup_notice = std::env::var(FALLBACK_REASON_ENV).ok();

    match preference {
        RendererPreference::Software => {}
        RendererPreference::OpenGlGlow => {
            let options = eframe::NativeOptions {
                viewport: main_viewport_builder(),
                renderer: eframe::Renderer::Glow,
                vsync: present_mode.glow_vsync(),
                ..Default::default()
            };

            let app_args = args.clone();
            let adapters_clone = detected_adapters.clone();
            let notice_clone = startup_notice.clone();

            struct SuppressGuard;
            impl Drop for SuppressGuard {
                fn drop(&mut self) {
                    crate::SUPPRESS_CRASH_DIALOG
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                }
            }
            crate::SUPPRESS_CRASH_DIALOG.store(true, std::sync::atomic::Ordering::SeqCst);
            let _suppress_guard = SuppressGuard;
            let run_outcome = panic::catch_unwind(AssertUnwindSafe(move || {
                eframe::run_native(
                    "RustRDP",
                    options,
                    Box::new(move |cc| {
                        let gl_name = cc
                            .gl
                            .as_ref()
                            .map(|gl| unsafe { gl.get_parameter_string(eframe::glow::RENDERER) })
                            .filter(|s| !s.trim().is_empty());
                        let label = match gl_name {
                            Some(name) => format!("OpenGL (glow) · {name}"),
                            None => "OpenGL (glow)".to_owned(),
                        };
                        let info = RuntimeGraphicsInfo {
                            active_backend_label: label,
                            active_renderer_pref: preference,
                            active_present_mode: present_mode,
                            detected_adapters: adapters_clone,
                            startup_notice: notice_clone,
                        };
                        Ok(Box::new(RdpClientApp::new(&app_args, info)))
                    }),
                )
            }));
            drop(_suppress_guard);

            match run_outcome {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(err)) => {
                    let reason = format!(
                        "OpenGL (glow) could not initialize ({err}); switched to CPU Direct GDI."
                    );
                    warn!(error = %err, "OpenGL (glow) initialization failed");
                    if try_relaunch_in_software_mode(&reason) {
                        return Ok(());
                    }
                    return Err(RdpClientError::Window(err.to_string()));
                }
                Err(panic_payload) => {
                    let pmsg = extract_panic_message(&*panic_payload);
                    let reason = format!(
                        "OpenGL (glow) driver failed ({pmsg}); switched to CPU Direct GDI."
                    );
                    warn!(panic = %pmsg, "OpenGL (glow) panicked");
                    if try_relaunch_in_software_mode(&reason) {
                        return Ok(());
                    }
                    crate::report_fatal_error(&reason);
                    return Err(RdpClientError::Window(reason));
                }
            }
        }
        RendererPreference::Auto
        | RendererPreference::Dx12
        | RendererPreference::Dx12Warp
        | RendererPreference::Vulkan
        | RendererPreference::OpenGlWgpu => {
            if let Some((existing, backend_label)) = probe_wgpu_setup(preference, remote_session) {
                let adapter_backend = existing.adapter.get_info().backend;
                let (wgpu_present_mode, present_notice) =
                    present_mode.resolve_for_wgpu_backend(adapter_backend);
                let combined_notice = startup_notice.clone().or(present_notice);

                let options = eframe::NativeOptions {
                    viewport: main_viewport_builder(),
                    renderer: eframe::Renderer::Wgpu,
                    wgpu_options: WgpuConfiguration {
                        present_mode: wgpu_present_mode,
                        desired_maximum_frame_latency: Some(1),
                        wgpu_setup: WgpuSetup::Existing(existing),
                        ..Default::default()
                    },
                    ..Default::default()
                };

                let app_args = args.clone();
                let info = RuntimeGraphicsInfo {
                    active_backend_label: backend_label.clone(),
                    active_renderer_pref: preference,
                    active_present_mode: present_mode,
                    detected_adapters: detected_adapters.clone(),
                    startup_notice: combined_notice,
                };

                struct SuppressGuard;
                impl Drop for SuppressGuard {
                    fn drop(&mut self) {
                        crate::SUPPRESS_CRASH_DIALOG
                            .store(false, std::sync::atomic::Ordering::SeqCst);
                    }
                }
                crate::SUPPRESS_CRASH_DIALOG.store(true, std::sync::atomic::Ordering::SeqCst);
                let _suppress_guard = SuppressGuard;
                let run_outcome = panic::catch_unwind(AssertUnwindSafe(move || {
                    eframe::run_native(
                        "RustRDP",
                        options,
                        Box::new(move |_cc| Ok(Box::new(RdpClientApp::new(&app_args, info)))),
                    )
                }));
                drop(_suppress_guard);

                match run_outcome {
                    Ok(Ok(())) => return Ok(()),
                    Ok(Err(err)) => {
                        let reason = format!(
                            "{} could not initialize surface ({err}); switched to CPU Direct GDI.",
                            preference.label()
                        );
                        warn!(
                            error = %err,
                            backend = %backend_label,
                            "wgpu window/surface initialization failed"
                        );
                        if try_relaunch_in_software_mode(&reason) {
                            return Ok(());
                        }
                        return Err(RdpClientError::Window(err.to_string()));
                    }
                    Err(panic_payload) => {
                        let pmsg = extract_panic_message(&*panic_payload);
                        warn!(
                            panic = %pmsg,
                            backend = %backend_label,
                            "wgpu panicked during run_native"
                        );
                        let is_present_err = pmsg.contains("present mode")
                            || pmsg.contains("PresentMode")
                            || pmsg.contains("Surface::configure");
                        if is_present_err && present_mode != PresentModePreference::AutoNoVsync {
                            let reason = format!(
                                "\"{}\" is not supported by {} surface; using Auto · No VSync.",
                                present_mode.label(),
                                backend_label
                            );
                            if try_relaunch_with_safe_present_mode(&reason) {
                                return Ok(());
                            }
                        }
                        let reason = format!(
                            "{} encountered a graphics error; switched to CPU Direct GDI.",
                            preference.label()
                        );
                        if try_relaunch_in_software_mode(&reason) {
                            return Ok(());
                        }
                        crate::report_fatal_error(&format!(
                            "RustRDP encountered an unexpected error:\n\n{pmsg}"
                        ));
                        return Err(RdpClientError::Window(pmsg));
                    }
                }
            } else if preference != RendererPreference::Auto {
                startup_notice = Some(format!(
                    "Requested renderer \"{}\" is unavailable on this machine; using CPU Direct GDI.",
                    preference.label()
                ));
            }
        }
    }

    let sw_label = if remote_session {
        "CPU direct GDI · BitBlt (Remote Desktop fast-path)".to_owned()
    } else {
        "CPU direct GDI · BitBlt".to_owned()
    };
    let info = RuntimeGraphicsInfo {
        active_backend_label: sw_label.clone(),
        active_renderer_pref: preference,
        active_present_mode: present_mode,
        detected_adapters,
        startup_notice,
    };
    info!(backend = %sw_label, "Launching RustRDP with direct-blit CPU GDI renderer");
    crate::software_host::run_direct_software_gui(args, info, main_viewport_builder())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_renderer_preference_values() {
        assert_eq!(RendererPreference::parse(None), RendererPreference::Auto);
        assert_eq!(
            RendererPreference::parse(Some("auto")),
            RendererPreference::Auto
        );
        assert_eq!(
            RendererPreference::parse(Some("software")),
            RendererPreference::Software
        );
        assert_eq!(
            RendererPreference::parse(Some("CPU")),
            RendererPreference::Software
        );
        assert_eq!(
            RendererPreference::parse(Some("gdi")),
            RendererPreference::Software
        );
        assert_eq!(
            RendererPreference::parse(Some("wgpu")),
            RendererPreference::Dx12
        );
        assert_eq!(
            RendererPreference::parse(Some("dx12")),
            RendererPreference::Dx12
        );
        assert_eq!(
            RendererPreference::parse(Some("warp")),
            RendererPreference::Dx12Warp
        );
        assert_eq!(
            RendererPreference::parse(Some("vulkan")),
            RendererPreference::Vulkan
        );
        assert_eq!(
            RendererPreference::parse(Some("opengl")),
            RendererPreference::OpenGlGlow
        );
        assert_eq!(
            RendererPreference::parse(Some("gles")),
            RendererPreference::OpenGlWgpu
        );
    }

    #[test]
    fn wgpu_has_enabled_native_backends() {
        let backends = wgpu::Instance::enabled_backend_features();
        assert!(
            !backends.is_empty(),
            "wgpu must have native backends (DX12/Vulkan/GL) enabled"
        );
        #[cfg(windows)]
        {
            assert!(
                backends.contains(wgpu::Backends::DX12),
                "Windows build must enable DirectX 12 wgpu backend"
            );
            assert!(
                backends.contains(wgpu::Backends::VULKAN),
                "Windows build must enable Vulkan wgpu backend"
            );
            assert!(
                backends.contains(wgpu::Backends::GL),
                "Windows build must enable OpenGL ES wgpu backend"
            );
        }
    }

    #[test]
    fn mailbox_resolves_safely_on_dx12_and_stays_mailbox_on_vulkan() {
        let (dx12_mode, dx12_notice) =
            PresentModePreference::Mailbox.resolve_for_wgpu_backend(wgpu::Backend::Dx12);
        assert_eq!(dx12_mode, wgpu::PresentMode::AutoNoVsync);
        assert!(dx12_notice.is_some());

        let (vk_mode, vk_notice) =
            PresentModePreference::Mailbox.resolve_for_wgpu_backend(wgpu::Backend::Vulkan);
        assert_eq!(vk_mode, wgpu::PresentMode::Mailbox);
        assert!(vk_notice.is_none());

        let (gl_mode, gl_notice) =
            PresentModePreference::Immediate.resolve_for_wgpu_backend(wgpu::Backend::Gl);
        assert_eq!(gl_mode, wgpu::PresentMode::AutoNoVsync);
        assert!(gl_notice.is_some());
    }
}
