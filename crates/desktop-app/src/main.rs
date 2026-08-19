mod app;

use app::SpreadsheetApp;
use tracing_subscriber::EnvFilter;

fn main() -> eframe::Result {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("desktop_app=info"));
    if let Err(error) = tracing_subscriber::fmt().with_env_filter(filter).try_init() {
        eprintln!("failed to initialize diagnostics: {error}");
    }

    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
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
