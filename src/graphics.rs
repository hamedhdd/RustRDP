use std::panic::{self, AssertUnwindSafe};

use eframe::egui::{self, ViewportBuilder};
use eframe::egui_wgpu::{WgpuConfiguration, WgpuSetup, WgpuSetupExisting};
use eframe::wgpu;
use egui_software_backend::SoftwareBackendAppConfiguration;
use tracing::{info, warn};

use crate::artwork::load_app_icon;
use crate::config::CliArgs;
use crate::error::{RdpClientError, Result};
use crate::gui::RdpClientApp;

const RENDERER_ENV: &str = "RUSTRDP_RENDERER";
const FALLBACK_RETRY_ENV: &str = "RUSTRDP_FALLBACK_RETRIED";

/// User- or environment-configurable rendering backend preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RendererPreference {
    /// Probe `wgpu` (DirectX 12 / Vulkan / WARP) and automatically fall back
    /// to the pure-Rust CPU GDI software rasterizer when no usable adapter exists.
    Auto,
    /// Force GPU / WARP (`wgpu`) rendering.
    Wgpu,
    /// Force pure-Rust CPU GDI software rendering (zero GPU / DirectX / OpenGL required).
    Software,
}

impl RendererPreference {
    pub fn from_env() -> Self {
        Self::parse(std::env::var(RENDERER_ENV).ok().as_deref())
    }

    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("software" | "cpu" | "gdi" | "softbuffer") => Self::Software,
            Some("wgpu" | "gpu" | "dx12" | "hardware") => Self::Wgpu,
            _ => Self::Auto,
        }
    }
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
        wgpu::Backend::Gl => "OpenGL",
        other => return format!("{other:?} ({})", info.name),
    };
    let kind = match info.device_type {
        wgpu::DeviceType::Cpu => "WARP software",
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

/// Probes `wgpu` for a working hardware or WARP adapter and verifies device creation
/// BEFORE creating any `winit::EventLoop` (which can only be created once per process on Windows).
///
/// Inside a Windows RDP session (`SM_REMOTESESSION != 0`), restricts probing on Windows
/// to DirectX 12 only so Vulkan/GL ICDs that cannot present to RDP virtual display HWNDs
/// do not produce false positives.
fn probe_wgpu_setup(remote_session: bool) -> Option<(WgpuSetupExisting, String)> {
    if wgpu::Instance::enabled_backend_features().is_empty() {
        warn!("No wgpu backend features enabled; using CPU GDI software renderer");
        return None;
    }

    struct SuppressGuard;
    impl Drop for SuppressGuard {
        fn drop(&mut self) {
            crate::SUPPRESS_CRASH_DIALOG.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
    crate::SUPPRESS_CRASH_DIALOG.store(true, std::sync::atomic::Ordering::SeqCst);
    let _guard = SuppressGuard;

    let result = panic::catch_unwind(AssertUnwindSafe(move || {
        let backends = if cfg!(windows) && remote_session {
            wgpu::Backends::DX12
        } else {
            wgpu::Backends::PRIMARY | wgpu::Backends::GL
        };

        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends,
            flags: wgpu::InstanceFlags::from_build_config().with_env(),
            backend_options: wgpu::BackendOptions::from_env_or_default(),
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
        });

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .ok()?;

        let mut candidates = instance.enumerate_adapters(backends);
        if candidates.is_empty() {
            // Explicitly attempt a software fallback adapter (e.g. DX12 WARP) if enumeration was empty.
            if let Ok(fallback) = rt.block_on(instance.request_adapter(
                &wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::LowPower,
                    compatible_surface: None,
                    force_fallback_adapter: true,
                },
            )) {
                candidates.push(fallback);
            }
        }

        if candidates.is_empty() {
            warn!(
                remote_session,
                "No compatible wgpu graphics adapter found; switching to CPU GDI software renderer"
            );
            return None;
        }

        candidates.sort_by_key(|a| std::cmp::Reverse(adapter_priority(&a.get_info())));

        for adapter in candidates {
            let info = adapter.get_info();
            let desc = build_device_descriptor(&adapter);
            match rt.block_on(adapter.request_device(&desc)) {
                Ok((device, queue)) => {
                    let label = format_adapter_label(&info);
                    info!(adapter = %label, "Selected wgpu graphics backend");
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
            warn!("wgpu probe panicked inside graphics driver; falling back to CPU GDI renderer");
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

/// Relaunches the current executable in pure CPU GDI software mode once if `eframe`
/// fails at window/swapchain creation time (since `winit` allows only one `EventLoop` per process).
fn try_relaunch_in_software_mode() -> bool {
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
        .spawn()
    {
        Ok(_) => true,
        Err(err) => {
            warn!(error = %err, "Failed to relaunch RustRDP in CPU software mode");
            false
        }
    }
}

/// Launches the RustRDP GUI using the best available graphics backend:
/// 1. DirectX 12 / Vulkan / WARP hardware-accelerated `wgpu` via `eframe` (with separate OS session windows),
/// 2. Pure-Rust CPU tile-cached software rasterizer via Win32 GDI (`softbuffer`), requiring zero GPU/DirectX/OpenGL
///    so RustRDP runs reliably inside Windows RDP sessions, servers, and headless VMs.
pub fn run_gui_with_fallback(args: CliArgs) -> Result<()> {
    let preference = RendererPreference::from_env();
    let remote_session = is_windows_remote_session();

    if preference != RendererPreference::Software {
        if let Some((existing, backend_label)) = probe_wgpu_setup(remote_session) {
            let options = eframe::NativeOptions {
                viewport: main_viewport_builder(),
                renderer: eframe::Renderer::Wgpu,
                wgpu_options: WgpuConfiguration {
                    wgpu_setup: WgpuSetup::Existing(existing),
                    ..Default::default()
                },
                ..Default::default()
            };

            let app_args = args.clone();
            let label_for_app = backend_label.clone();
            match eframe::run_native(
                "RustRDP",
                options,
                Box::new(move |_cc| Ok(Box::new(RdpClientApp::new(&app_args, label_for_app)))),
            ) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    warn!(
                        error = %err,
                        backend = %backend_label,
                        "wgpu window/surface initialization failed"
                    );
                    if preference == RendererPreference::Auto && try_relaunch_in_software_mode() {
                        return Ok(());
                    }
                    return Err(RdpClientError::Window(err.to_string()));
                }
            }
        }

        if preference == RendererPreference::Wgpu {
            return Err(RdpClientError::Window(
                "No compatible wgpu graphics adapter found (RUSTRDP_RENDERER=wgpu)".to_owned(),
            ));
        }
    }

    let sw_label = if remote_session {
        "CPU software · GDI (Remote Desktop safe)".to_owned()
    } else {
        "CPU software · GDI".to_owned()
    };
    info!(backend = %sw_label, "Launching RustRDP with CPU software renderer");
    run_software_gui(args, sw_label)
}

fn run_software_gui(args: CliArgs, backend_label: String) -> Result<()> {
    let settings = SoftwareBackendAppConfiguration::new().viewport_builder(main_viewport_builder());

    egui_software_backend::run_app_with_software_backend(settings, move |_ctx: egui::Context| {
        RdpClientApp::new(&args, backend_label.clone())
    })
    .map_err(|e| RdpClientError::Window(format!("CPU software renderer failed: {e}")))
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
            RendererPreference::Wgpu
        );
        assert_eq!(
            RendererPreference::parse(Some("dx12")),
            RendererPreference::Wgpu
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
        assert!(
            backends.contains(wgpu::Backends::DX12),
            "Windows build must enable DirectX 12 wgpu backend"
        );
    }
}
