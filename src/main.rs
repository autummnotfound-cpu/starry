#![cfg_attr(all(not(debug_assertions), windows), windows_subsystem = "windows")]

mod app;
mod audio;
mod capture;
mod clips;
mod config;
mod platform;
mod player;
mod recording;
mod selftest;

use std::sync::Arc;

use eframe::egui;

const ICON_SIZE: u32 = 64;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--selftest") {
        let code = selftest::run();
        std::process::exit(code);
    }

    let icon = egui::IconData {
        rgba: platform::star_icon_rgba(ICON_SIZE),
        width: ICON_SIZE,
        height: ICON_SIZE,
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1180.0, 760.0])
            .with_min_inner_size([980.0, 660.0])
            .with_title(format!("Starry — {}", platform::EDITION_NAME))
            .with_icon(Arc::new(icon)),
        ..Default::default()
    };
    let _ = eframe::run_native(
        "Starry",
        options,
        Box::new(|cc| Ok(Box::new(app::StarryApp::new(cc)))),
    );
}
