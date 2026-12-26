//! The program's entry point: logging, the graphics backend and the window.
//! Everything else is in [`app`].

mod app;

use app::SpreadsheetApp;
use tracing_subscriber::EnvFilter;

/// Sets up logging (`RUST_LOG`, only the app's own messages by default) and
/// runs the window until it closes.
fn main() -> eframe::Result {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("desktop_app=info"));
    if let Err(error) = tracing_subscriber::fmt().with_env_filter(filter).try_init() {
        eprintln!("failed to initialize diagnostics: {error}");
    }

    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        wgpu_options: wgpu_options(),
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Infinite Streaming Spreadsheet")
            .with_inner_size([1100.0, 720.0])
            .with_min_inner_size([480.0, 320.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Infinite Streaming Spreadsheet",
        options,
        Box::new(|cc| Ok(Box::new(SpreadsheetApp::new(cc)?))),
    )
}

/// Prefers DX12 on Windows, where some Vulkan drivers crashed, unless
/// `WGPU_BACKEND` selects a backend explicitly.
#[cfg(target_os = "windows")]
fn wgpu_options() -> eframe::egui_wgpu::WgpuConfiguration {
    use eframe::egui_wgpu::{WgpuConfiguration, WgpuSetup, WgpuSetupCreateNew, wgpu};

    let mut setup = WgpuSetupCreateNew::without_display_handle();
    if wgpu::Backends::from_env().is_none() {
        setup.instance_descriptor.backends = wgpu::Backends::DX12;
    }
    WgpuConfiguration {
        wgpu_setup: WgpuSetup::CreateNew(setup),
        ..WgpuConfiguration::default()
    }
}

/// Leaves the choice of graphics backend to wgpu.
#[cfg(not(target_os = "windows"))]
fn wgpu_options() -> eframe::egui_wgpu::WgpuConfiguration {
    eframe::egui_wgpu::WgpuConfiguration::default()
}
