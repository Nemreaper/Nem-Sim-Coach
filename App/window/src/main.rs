#![cfg_attr(all(not(debug_assertions), not(test)), windows_subsystem = "windows")]
//! Desktop window for the Nem Sim Coach engine.
mod app;
mod draw;
mod model;
mod theme;
mod views;

pub const APP_NAME: &str = "Nem Sim Coach";

fn parse_args() -> app::Args {
    let mut a = app::Args::default();
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let mut v = || it.next().unwrap_or_default();
        match k.as_str() {
            "--root" => a.root = Some(v().into()),
            "--shot" => a.shot = Some(v().into()),
            "--tab" => a.tab = Some(v()),
            "--char" => a.character = Some(v()),
            "--run" => a.run = Some(v()),
            "--focus" => a.focus = Some(v()),
            "--size" => {
                let s = v();
                if let Some((w, h)) = s.split_once('x') {
                    a.size = w.parse().ok().zip(h.parse().ok());
                }
            }
            _ => {}
        }
    }
    a
}

fn main() -> eframe::Result {
    let args = parse_args();
    let size = args.size.unwrap_or((1440.0, 900.0));
    let mut viewport = eframe::egui::ViewportBuilder::default()
        .with_title(APP_NAME)
        .with_inner_size([size.0, size.1])
        .with_min_inner_size([1180.0, 720.0])
        .with_icon(draw::icon());
    if args.shot.is_some() {
        viewport = viewport.with_clamp_size_to_monitor_size(false);
    }
    let options = eframe::NativeOptions {
        viewport,
        centered: true,
        ..Default::default()
    };
    eframe::run_native(
        APP_NAME,
        options,
        Box::new(move |cc| Ok(Box::new(app::App::new(cc, args)))),
    )
}
