#![cfg_attr(
    all(target_os = "windows", not(debug_assertions), not(test)),
    windows_subsystem = "windows"
)]
//! Desktop window for the Nem Sim Coach engine.
mod app;
mod app_state;
mod atomic_fs;
mod cdn_cache;
mod draw;
mod engine_mgr;
mod model;
mod net_http;
mod raidbots_import;
mod self_update;
mod sim_runner;
mod sim_view;
mod theme;
mod updater;
mod views;
mod weekly_plan_view;

pub const APP_NAME: &str = "Nem Sim Coach";

fn parse_args() -> app::Args {
    let args: Vec<String> = std::env::args().skip(1).collect();
    parse_args_slice(&args)
}

fn parse_args_slice(args: &[String]) -> app::Args {
    let mut a = app::Args::default();
    let mut it = args.iter();
    while let Some(k) = it.next() {
        let mut v = || it.next().cloned().unwrap_or_default();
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
    use super::{app_icon, parse_args_slice};
    use std::path::PathBuf;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parse_args_slice_parses_all_supported_flags() {
        let a = parse_args_slice(&argv(&[
            "--root",
            "workspace_dir",
            "--shot",
            "out/frame.png",
            "--tab",
            "upgrades",
            "--char",
            "rogue/sub",
            "--run",
            "scan",
            "--focus",
            "both",
            "--size",
            "1920x1080",
        ]));
        assert_eq!(a.root, Some(PathBuf::from("workspace_dir")));
        assert_eq!(a.shot, Some(PathBuf::from("out/frame.png")));
        assert_eq!(a.tab.as_deref(), Some("upgrades"));
        assert_eq!(a.character.as_deref(), Some("rogue/sub"));
        assert_eq!(a.run.as_deref(), Some("scan"));
        assert_eq!(a.focus.as_deref(), Some("both"));
        assert_eq!(a.size, Some((1920.0, 1080.0)));
    }

    #[test]
    fn parse_args_slice_handles_empty_unknown_invalid_size_and_missing_values() {
        let empty = parse_args_slice(&[]);
        assert!(empty.root.is_none());
        assert!(empty.shot.is_none());
        assert!(empty.tab.is_none());
        assert!(empty.character.is_none());
        assert!(empty.run.is_none());
        assert!(empty.focus.is_none());
        assert!(empty.size.is_none());

        let unknown_and_repeat = parse_args_slice(&argv(&[
            "--unknown",
            "stray",
            "--focus",
            "m+",
            "--focus",
            "raid",
            "--size",
            "1280",
        ]));
        assert_eq!(unknown_and_repeat.focus.as_deref(), Some("raid"));
        assert_eq!(unknown_and_repeat.size, None);

        for bad_size in ["axb", "1280x", "x720", "1280x720x2"] {
            let parsed = parse_args_slice(&argv(&["--size", bad_size]));
            assert_eq!(parsed.size, None, "expected None for --size {bad_size}");
        }

        let trailing = parse_args_slice(&argv(&["--tab"]));
        assert_eq!(trailing.tab.as_deref(), Some(""));
    }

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

    #[test]
    fn deep_module_invariants_and_churn_guards_hold() {
        use std::path::Path;

        let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let sim_runner_src = std::fs::read_to_string(src_dir.join("sim_runner.rs")).unwrap();
        assert!(
            !sim_runner_src.contains("OnceLock"),
            "sim_runner.rs must not own OnceLock Raidbots caches"
        );
        assert!(
            !sim_runner_src.contains("eframe::"),
            "sim_runner.rs must remain decoupled from eframe::egui"
        );
        assert!(
            !sim_runner_src.contains("trait SimcExecutor"),
            "sim_runner.rs must not add a speculative SimcExecutor trait"
        );

        fn prod_section(src: &str) -> &str {
            let cutoff = src
                .find("\n#[cfg(test)]\nmod ")
                .or_else(|| src.find("\r\n#[cfg(test)]\r\nmod "))
                .or_else(|| src.find("\nmod tests"))
                .unwrap_or(src.len());
            &src[..cutoff]
        }

        for ui_file in ["app.rs", "sim_view.rs", "views.rs", "weekly_plan_view.rs"] {
            let ui_src = std::fs::read_to_string(src_dir.join(ui_file)).unwrap();
            let prod_src = prod_section(&ui_src);
            assert!(
                !prod_src.contains(".is_file(")
                    && !prod_src.contains("fs::metadata(")
                    && !prod_src.contains("probe_raidbots_data(")
                    && !prod_src.contains("derive_droptimizer_run_info("),
                "{ui_file} must not perform uncached UI-thread filesystem stat() or run-meta I/O calls"
            );
        }

        // In app_state.rs, only ReadinessProbe's throttled probe entries may touch the filesystem
        // (1 `.is_file(` in PathProbeEntry, 1 `probe_raidbots_data(` in RaidbotsProbeEntry, 0 `fs::metadata(`).
        let app_state_src = std::fs::read_to_string(src_dir.join("app_state.rs")).unwrap();
        let app_state_prod = prod_section(&app_state_src);
        assert_eq!(
            app_state_prod.matches(".is_file(").count(),
            1,
            "app_state.rs must route all path existence checks through PathProbeEntry"
        );
        assert_eq!(
            app_state_prod.matches("probe_raidbots_data(").count(),
            1,
            "app_state.rs must route all Raidbots readiness/date checks through RaidbotsProbeEntry"
        );
        assert_eq!(
            app_state_prod.matches("fs::metadata(").count(),
            0,
            "app_state.rs must not call fs::metadata directly outside ReadinessProbe"
        );

        for entry in std::fs::read_dir(&src_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) == Some("rs")
                && path.file_name().and_then(|n| n.to_str()) != Some("main.rs")
            {
                let content = std::fs::read_to_string(&path).unwrap();
                assert!(
                    !content.contains("\"/C\", \"start\""),
                    "{} must use net_http::open_https_url instead of cmd /C start",
                    path.display()
                );
            }
        }

        assert!(
            crate::net_http::USER_AGENT.ends_with(env!("CARGO_PKG_VERSION")),
            "net_http::USER_AGENT must stay in sync with CARGO_PKG_VERSION"
        );
    }
}
