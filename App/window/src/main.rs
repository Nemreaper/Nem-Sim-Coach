#![cfg_attr(
    all(target_os = "windows", not(debug_assertions), not(test)),
    windows_subsystem = "windows"
)]
//! Desktop window for the Nem Sim Coach engine.
mod app;
mod draw;
mod engine_mgr;
mod model;
mod raidbots_import;
mod sim_runner;
mod sim_view;
mod theme;
mod updater;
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

/// Window and taskbar icon (64x64 raw RGBA).
fn app_icon() -> eframe::egui::IconData {
    const N: u32 = 64;
    eframe::egui::IconData {
        rgba: include_bytes!("../assets/icon_64.rgba").to_vec(),
        width: N,
        height: N,
    }
}

fn main() -> eframe::Result {
    updater::cleanup_stale_old_binary();
    let args = parse_args();
    let size = args.size.unwrap_or((1440.0, 900.0));
    let mut viewport = eframe::egui::ViewportBuilder::default()
        .with_title(APP_NAME)
        .with_inner_size([size.0, size.1])
        .with_min_inner_size([1180.0, 720.0])
        .with_icon(app_icon());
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

#[cfg(test)]
mod tests {
    use super::app_icon;

    #[test]
    fn embedded_icon_is_valid_64x64_rgba() {
        let icon = app_icon();
        assert_eq!(icon.width, 64);
        assert_eq!(icon.height, 64);
        assert_eq!(icon.rgba.len(), 64 * 64 * 4);
        assert!(
            icon.rgba.chunks_exact(4).any(|px| px[3] > 0),
            "embedded icon must contain non-zero alpha pixels"
        );
    }
}
