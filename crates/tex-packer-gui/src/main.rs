#![forbid(unsafe_code)]

mod app;
mod ui;
mod worker;

use crate::app::TexPackerApp;

fn main() -> eframe::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_target(false)
        .init();

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("tex-packer — Atlas Inspector & Project Editor")
            .with_inner_size([1360.0, 860.0])
            .with_min_inner_size([960.0, 620.0]),
        ..Default::default()
    };

    let initial_path = std::env::args_os().nth(1).map(std::path::PathBuf::from);

    eframe::run_native(
        "tex-packer-gui",
        native_options,
        Box::new(move |cc| Ok(Box::new(TexPackerApp::new(cc, initial_path)))),
    )
}
