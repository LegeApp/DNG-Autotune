//! jxl-batch-studio: browse a photo folder, autotune, batch-encode to JXL/JPEG.

mod app;
mod fonts;
mod jobs;
mod metadata;
mod places;

fn main() {
    let config = liminalkit_windowing::WindowConfig::new("JXL Batch Studio", 1360.0, 840.0)
        .min_size(1100.0, 640.0);
    if let Err(error) = liminalkit_windowing::run_app(app::StudioApp::new(), config) {
        eprintln!("jxl-batch-studio: {error}");
        std::process::exit(1);
    }
}
