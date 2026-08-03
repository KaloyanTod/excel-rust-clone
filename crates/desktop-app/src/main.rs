mod app;
mod input;

use app::{AppEvent, DesktopApplication};
use tracing_subscriber::EnvFilter;
use winit::event_loop::{ControlFlow, EventLoop};

fn main() {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("desktop_app=info"));
    if let Err(error) = tracing_subscriber::fmt().with_env_filter(filter).try_init() {
        eprintln!("failed to initialize diagnostics: {error}");
    }

    let event_loop = match EventLoop::<AppEvent>::with_user_event().build() {
        Ok(event_loop) => event_loop,
        Err(error) => {
            tracing::error!(%error, "failed to create the desktop event loop");
            return;
        }
    };
    event_loop.set_control_flow(ControlFlow::Wait);

    let mut application = DesktopApplication::new(event_loop.create_proxy());
    if let Err(error) = event_loop.run_app(&mut application) {
        tracing::error!(%error, "desktop event loop terminated with an error");
    }
}
