#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod audio;
mod capture;
mod clips;
mod config;
mod recording;
mod selftest;
mod winutil;

use eframe::egui;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--selftest") {
        let code = selftest::run();
        std::process::exit(code);
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1180.0, 760.0])
            .with_min_inner_size([980.0, 660.0])
            .with_title("Starry"),
        ..Default::default()
    };
    let _ = eframe::run_native(
        "Starry",
        options,
        Box::new(|cc| Ok(Box::new(app::StarryApp::new(cc)))),
    );
}
