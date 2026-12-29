#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod audio;
mod ff;
mod flow;
mod frame;
mod model;
mod preview;
mod proxy;
mod render;
#[cfg(test)]
mod shot;
mod theme;
mod timeline;

use eframe::egui;

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--render") {
        std::process::exit(render::cli(&args[1..]));
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Reditor")
            .with_inner_size([1440.0, 880.0])
            .with_min_inner_size([1000.0, 620.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        "Reditor",
        options,
        Box::new(move |cc| Ok(Box::new(app::App::new(cc.egui_ctx.clone(), args)))),
    )
}
