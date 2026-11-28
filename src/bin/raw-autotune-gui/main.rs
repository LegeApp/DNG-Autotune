//! raw-autotune-gui: browse photo folders, develop RAWs with raw-autotune,
//! and batch-encode to JPEG XL, JPEG, TIFF or PNG.
//!
//! Formerly JXL Batch Studio, merged into raw-autotune as its GUI front end.

// A GUI: no console window on Windows. Errors at start-up go to a message
// box instead of a console nobody sees.
#![cfg_attr(not(test), windows_subsystem = "windows")]

mod advanced;
mod app;
mod fonts;
mod history_ui;
mod jobs;
mod metadata;
mod places;
mod source;

fn main() {
    let config = liminalkit_windowing::WindowConfig::new("raw-autotune", 1360.0, 840.0)
        .min_size(1100.0, 640.0);
    if let Err(error) = liminalkit_windowing::run_app(app::StudioApp::new(), config) {
        let message = format!("raw-autotune-gui could not start: {error}");
        eprintln!("{message}");
        let _ = rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Error)
            .set_title("raw-autotune")
            .set_description(message)
            .show();
        std::process::exit(1);
    }
}
