#![forbid(unsafe_code)]
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod canvas;
mod edit;
mod find;
mod inspector;
mod pages;
mod theme;

use eframe::egui;

fn main() -> eframe::Result {
    let input = std::env::args_os().nth(1).map(std::path::PathBuf::from);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_icon(theme::icon())
            .with_inner_size([1240.0, 840.0])
            .with_min_inner_size([860.0, 560.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        "PDFWeave Studio",
        options,
        Box::new(move |cc| Ok(Box::new(app::Studio::new(&cc.egui_ctx, input)))),
    )
}
