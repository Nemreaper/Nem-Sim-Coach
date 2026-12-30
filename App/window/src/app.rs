//! Desktop window shell: top bar, right rail, toast overlay, screenshot driver, and page dispatch.
//! Headless workspace state, readiness probes, and job slots live in [`crate::app_state`].
use crate::app_state::WorkspaceState;
pub use crate::app_state::{Args, Tab, cols, focus_delta, focus_tag, row_tag, spec_color};
pub use crate::atomic_fs::ymd;
use crate::draw::*;
use crate::engine_mgr;
use crate::sim_view;
use crate::theme::*;
use crate::updater;
use eframe::egui::{self, Align2, Frame, Rect, Stroke, StrokeKind, Ui, pos2, vec2};
use engine::rank::{self, Focus, Report};
use engine::simc_json::Tag;
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub const RAIL_W: f32 = 316.0;
pub const TOP_H: f32 = 52.0;
pub const PAD: f32 = 20.0;
pub const BRAND_ICON_SIZE: f32 = 28.0;

/// Machined obsidian Emerald `Nem Sim Coach` app icon PNG embedded for the top-left brand lockup.
pub(crate) const BRAND_ICON_PNG: &[u8] = include_bytes!("../assets/icon_256.png");

/// Decodes the embedded Emerald `Nem Sim Coach` PNG into an egui `ColorImage`.
pub(crate) fn brand_icon_image() -> egui::ColorImage {
    let mut dec = png::Decoder::new(std::io::Cursor::new(BRAND_ICON_PNG));
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = dec
        .read_info()
        .expect("embedded icon_256.png must have a valid PNG header");
    let buf_size = reader
        .output_buffer_size()
        .expect("embedded icon_256.png must report a valid buffer size");
    let mut buf = vec![0u8; buf_size];
    let info = reader
        .next_frame(&mut buf)
        .expect("embedded icon_256.png must decode cleanly");
    let pixels = &buf[..info.buffer_size()];
    let rgba: Vec<u8> = match info.color_type {
        png::ColorType::Rgba => pixels.to_vec(),
        png::ColorType::Rgb => pixels
            .chunks_exact(3)
            .flat_map(|c| [c[0], c[1], c[2], 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => pixels
            .chunks_exact(2)
            .flat_map(|c| [c[0], c[0], c[0], c[1]])
            .collect(),
        png::ColorType::Grayscale => pixels.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        other => panic!("unsupported icon_256.png color type: {other:?}"),
    };
    egui::ColorImage::from_rgba_unmultiplied([info.width as usize, info.height as usize], &rgba)
}

struct Shot {
    path: PathBuf,
    requested: bool,
    done: Arc<AtomicBool>,
}

pub struct App {
    pub state: WorkspaceState,
    toast: Option<(String, f64, bool)>,
    shot: Option<Shot>,
    brand_icon: Option<egui::TextureHandle>,
    frames: u64,
}

impl Deref for App {
    type Target = WorkspaceState;

    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl DerefMut for App {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

impl App {
    pub fn new(cc: &eframe::CreationContext, args: Args) -> App {
        install(&cc.egui_ctx);
        let shot = args.shot.clone().map(|path| Shot {
            path,
            requested: false,
            done: Arc::new(AtomicBool::new(false)),
        });
        let brand_icon = Some(cc.egui_ctx.load_texture(
            "nem-sim-coach-brand-icon",
            brand_icon_image(),
            egui::TextureOptions::LINEAR,
        ));
        let state = WorkspaceState::start_desktop(&cc.egui_ctx, args);
        App {
            state,
            toast: None,
            shot,
            brand_icon,
            frames: 0,
        }
    }

    fn ensure_brand_icon(&mut self, ctx: &egui::Context) -> egui::TextureId {
        self.brand_icon
            .get_or_insert_with(|| {
                ctx.load_texture(
                    "nem-sim-coach-brand-icon",
                    brand_icon_image(),
                    egui::TextureOptions::LINEAR,
                )
            })
            .id()
    }

    pub fn pick_existing_simc(&mut self, ui: &Ui) {
        if self.install_in_progress || self.is_simc_busy() {
            return;
        }
        let mut dialog = rfd::FileDialog::new();
        #[cfg(windows)]
        {
            dialog = dialog
                .set_title("Select SimulationCraft executable (simc.exe)")
                .add_filter("SimulationCraft executable", &["exe"]);
        }
        #[cfg(target_os = "macos")]
        {
            dialog = dialog.set_title("Select SimulationCraft (simc or SimulationCraft.app)");
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            dialog = dialog.set_title("Select SimulationCraft binary (simc)");
        }
        let Some(path) = dialog.pick_file() else {
            return;
        };
        self.verify_simc_candidate(path, ui.ctx());
    }

    pub fn open_simc_download(&mut self, ui: &Ui) {
        if let Err(e) = engine_mgr::open_simc_download_page() {
            self.toast(ui, format!("Could not open browser: {e}"));
        }
    }

    pub fn pick_and_import_local_json(&mut self, ui: &Ui) {
        if self.install_in_progress || self.is_import_busy() || self.root.is_none() {
            return;
        }
        let Some(path) = rfd::FileDialog::new()
            .set_title("Open SimulationCraft or Raidbots JSON report")
            .add_filter("JSON report", &["json"])
            .pick_file()
        else {
            return;
        };
        self.start_local_json_import_path(path, ui.ctx());
    }

    pub fn confirm_install_update(&mut self, ui: &Ui) {
        if self.state.begin_deferred_install().is_ok() {
            ui.ctx().request_repaint();
        }
    }

    fn execute_pending_install(&mut self, ui: &Ui) {
        let cwd = std::env::current_dir().ok();
        let res = self.state.finish_deferred_install_with(
            crate::self_update::TargetPlatform::current(),
            std::process::id(),
            cwd.as_deref(),
            crate::self_update::RetryPolicy::production_swap(),
            &crate::self_update::RealFileOps,
            &crate::self_update::RealExtractor,
            &crate::updater::DesktopLauncher,
        );
        if res.is_ok() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    pub fn toast(&mut self, ui: &Ui, text: String) {
        self.toast = Some((text, ui.input(|i| i.time), false));
    }

    pub fn toast_warning(&mut self, ui: &Ui, text: String) {
        self.toast = Some((text, ui.input(|i| i.time), true));
    }

    #[cfg(test)]
    pub(crate) fn from_state_for_test(state: WorkspaceState) -> Self {
        Self {
            state,
            toast: None,
            shot: None,
            brand_icon: None,
            frames: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn run_ui_for_test(&mut self, ui: &mut Ui) {
        self.render_shell(ui);
    }
}

impl eframe::App for App {
    fn clear_color(&self, _v: &egui::Visuals) -> [f32; 4] {
        BG.to_normalized_gamma_f32()
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.render_shell(ui);
        self.frames += 1;
        let ctx = ui.ctx().clone();
        self.screenshot(&ctx);
    }
}

impl App {
    fn render_shell(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let native = ctx.content_rect().size() * ctx.zoom_factor();
        let zoom = (native.x / 2560.0).min(native.y / 1440.0).clamp(1.0, 1.5);
        if (zoom - ctx.zoom_factor()).abs() > 0.02 {
            ctx.set_zoom_factor(zoom);
        }
        self.poll();
        if self
            .updater
            .pending_install
            .as_ref()
            .is_some_and(|p| p.painted_once)
        {
            self.execute_pending_install(ui);
        } else if self.updater.auto_install_when_ready
            && matches!(
                self.updater.phase,
                updater::UpdatePhase::ReadyToInstall { .. }
            )
        {
            self.updater.auto_install_when_ready = false;
            if self.can_install_update_now() {
                self.confirm_install_update(ui);
            }
        }
        if !ctx.text_edit_focused() {
            let mut copy_ksl_shortcut = false;
            ctx.input(|i| {
                if i.modifiers.command && !i.modifiers.alt {
                    if i.modifiers.shift && i.key_pressed(egui::Key::C) {
                        copy_ksl_shortcut = true;
                    } else if !i.modifiers.shift {
                        for (idx, key) in [
                            egui::Key::Num1,
                            egui::Key::Num2,
                            egui::Key::Num3,
                            egui::Key::Num4,
                            egui::Key::Num5,
                            egui::Key::Num6,
                            egui::Key::Num7,
                        ]
                        .into_iter()
                        .enumerate()
                        {
                            if i.key_pressed(key) {
                                self.tab = Tab::ALL[idx];
                            }
                        }
                    }
                }
            });
            if copy_ksl_shortcut {
                match self.ksl() {
                    Ok((s, n)) => {
                        ctx.copy_text(s);
                        self.pending_toast =
                            Some((format!("Copied KeystoneLoot string with {n} items"), false));
                    }
                    Err(e) => {
                        self.pending_toast =
                            Some((format!("Cannot copy KeystoneLoot string: {e}"), false));
                    }
                }
            }
        }
        if let Some((t, is_warn)) = self.pending_toast.take() {
            if is_warn {
                self.toast_warning(ui, t);
            } else {
                self.toast(ui, t);
            }
        }
        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG))
            .show(ui, |ui| {
                let full = ui.max_rect();
                let top = Rect::from_min_size(full.min, vec2(full.width(), TOP_H));
                at(ui, top, |ui| self.top_bar(ui, top));
                let rail = Rect::from_min_max(
                    pos2(full.right() - RAIL_W, top.bottom()),
                    full.right_bottom(),
                );
                let main = Rect::from_min_max(
                    pos2(full.left(), top.bottom()),
                    pos2(rail.left(), full.bottom()),
                );
                at(ui, rail, |ui| self.rail(ui, rail));
                let mut body_top = top.bottom() + 12.0;
                if let updater::UpdatePhase::Error {
                    message,
                    retryable: false,
                    ..
                } = &self.updater.phase
                {
                    let msg = message.clone();
                    let err_bounds = Rect::from_min_max(
                        pos2(main.left() + PAD, body_top),
                        pos2(main.right() - PAD, main.bottom() - PAD),
                    );
                    let used_h = at(ui, err_bounds, |ui| {
                        let resp = Frame::new()
                            .fill(egui::Color32::from_rgb(0x2A, 0x18, 0x1D))
                            .stroke(Stroke::new(1.0, LOSS))
                            .corner_radius(egui::CornerRadius::same(6))
                            .inner_margin(egui::Margin::symmetric(14, 10))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(egui::RichText::new(msg).font(semi(12.0)).color(INK));
                            });
                        resp.response.rect.height()
                    });
                    if used_h > 0.0 {
                        body_top += used_h + 10.0;
                    }
                }
                if self.tab != Tab::Sim
                    && self.tab != Tab::WeeklyPlan
                    && !self.chars.is_empty()
                    && !self.settings.setup_banner_dismissed
                    && ((!self.simc_ready() && !self.sim_ui.checking_simc)
                        || !self.raidbots_files_ready())
                {
                    let banner_bounds = Rect::from_min_max(
                        pos2(main.left() + PAD, body_top),
                        pos2(main.right() - PAD, main.bottom() - PAD),
                    );
                    let banner_h = at(ui, banner_bounds, |ui| {
                        sim_view::draw_setup_banner(self, ui)
                    });
                    if banner_h > 0.0 {
                        body_top += banner_h + 10.0;
                    }
                }
                let body = Rect::from_min_max(
                    pos2(main.left() + PAD, body_top),
                    pos2(main.right() - PAD, main.bottom() - PAD),
                );
                at(ui, body, |ui| {
                    if self.tab == Tab::Sim {
                        sim_view::draw_sim_page(self, ui, body);
                    } else if self.tab == Tab::WeeklyPlan {
                        crate::weekly_plan_view::draw_weekly_plan_page(self, ui, body);
                    } else if !self.loaded {
                        empty(ui, body, "Reading sim results…", "");
                    } else if self.chars.is_empty() {
                        sim_view::draw_sim_page(self, ui, body);
                    } else {
                        match self.tab {
                            Tab::Overview => crate::views::overview(self, ui, body),
                            Tab::Upgrades => crate::views::upgrades(self, ui, body),
                            Tab::Farm => crate::views::farm(self, ui, body),
                            Tab::Talents => crate::views::talents(self, ui, body),
                            Tab::Runs => crate::views::runs(self, ui, body),
                            Tab::Sim => sim_view::draw_sim_page(self, ui, body),
                            Tab::WeeklyPlan => {
                                crate::weekly_plan_view::draw_weekly_plan_page(self, ui, body)
                            }
                        }
                    }
                });
                self.draw_toast(ui, main);
            });
        if let Some(pending) = self.updater.pending_install.as_mut()
            && !pending.painted_once
        {
            pending.painted_once = true;
            ctx.request_repaint();
        }
    }
}

fn empty(ui: &mut Ui, r: Rect, title: &str, body: &str) {
    let p = ui.painter();
    card(p, r);
    p.text(
        r.center() - vec2(0.0, 14.0),
        Align2::CENTER_CENTER,
        title,
        display(20.0),
        INK,
    );
    if !body.is_empty() {
        let w = (r.width() - 80.0).min(620.0);
        let g = {
            let mut j = egui::text::LayoutJob::single_section(
                body.to_owned(),
                egui::TextFormat {
                    font_id: body_font(),
                    color: INK2,
                    ..Default::default()
                },
            );
            j.wrap.max_width = w;
            j.halign = egui::Align::Center;
            p.layout_job(j)
        };
        p.galley(pos2(r.center().x, r.center().y + 10.0), g, INK2);
    }
}

fn body_font() -> egui::FontId {
    body(14.0)
}

impl App {
    fn top_bar(&mut self, ui: &mut Ui, r: Rect) {
        let icon_tex_id = self.ensure_brand_icon(ui.ctx());
        let p = ui.painter().clone();
        p.rect_filled(r, 0.0, RAIL);
        p.line_segment(
            [
                pos2(r.left(), r.bottom() - 0.5),
                pos2(r.right(), r.bottom() - 0.5),
            ],
            Stroke::new(1.0, BORDER),
        );
        let cy = r.center().y;
        let compact = r.width() < 1260.0;

        // Top-left brand lockup: 28x28 Emerald PNG app icon + 16px Bold "Nem Sim Coach"
        // ("Nem " in INK, "Sim Coach" in ORANGE with normal word spacing).
        let icon_r = Rect::from_min_size(
            pos2(r.left() + 16.0, cy - BRAND_ICON_SIZE / 2.0),
            vec2(BRAND_ICON_SIZE, BRAND_ICON_SIZE),
        );
        p.image(
            icon_tex_id,
            icon_r,
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            egui::Color32::WHITE,
        );
        let mut title_x = icon_r.right() + 12.0;
        for (word, col) in [("Nem ", INK), ("Sim Coach", ORANGE)] {
            let g = p.layout_no_wrap(word.to_owned(), display(16.0), col);
            let w = g.size().x;
            p.galley(pos2(title_x, cy - g.size().y / 2.0), g, col);
            title_x += w;
        }
        let tabs_left = title_x + 16.0;

        // Pre-measure right-side utility controls so all 7 tabs fit cleanly with zero overlap at 1180x720.
        let engine_ok = self.simc_ready() && self.raidbots_files_ready();
        let status_label = if self.is_downloading() {
            "Sync…"
        } else if self.sim_ui.checking_simc {
            "Scan…"
        } else if engine_ok {
            "simc"
        } else {
            "Setup"
        };
        let dot_col = if self.is_downloading() || self.sim_ui.checking_simc {
            ORANGE
        } else if engine_ok {
            WIN
        } else {
            GOLD
        };
        let label_g = p.layout_no_wrap(status_label.to_owned(), semi(13.0), INK);
        let pill_w = label_g.size().x + 28.0;
        let pill_r = Rect::from_min_size(
            pos2(r.right() - 16.0 - pill_w, cy - 16.0),
            vec2(pill_w, 32.0),
        );
        let items = ["M+", "Raid", "Both"];
        let sw = segmented_width(&p, &items).max(148.0);
        let sr = Rect::from_min_size(pos2(pill_r.left() - 10.0 - sw, cy - 16.0), vec2(sw, 32.0));

        const UPDATE_BTN_W: f32 = 114.0;
        let update_btn = self
            .updater
            .top_bar_button(self.install_in_progress, self.active_update_blocking_job());
        let rank_by_w = p
            .layout_no_wrap("RANK BY".to_owned(), semi(12.0), MUTED)
            .size()
            .x;
        let up_pill_w = update_btn.as_ref().map(|_| UPDATE_BTN_W);
        let right_reserved = match up_pill_w {
            Some(uw) => sr.left() - uw - 12.0,
            None => sr.left() - 8.0,
        };

        // Primary navigation tabs inside canonical 38px #090909 well (8px radius, 3px pad) + 32px tabs.
        let raw_widths: Vec<f32> = Tab::ALL
            .into_iter()
            .map(|t| tab_width(&p, t.label()))
            .collect();
        let tab_gap = 2.0;
        let pill_pad = 3.0;
        let raw_inner: f32 =
            raw_widths.iter().sum::<f32>() + (Tab::ALL.len().saturating_sub(1) as f32) * tab_gap;
        let max_pill_w = (right_reserved - tabs_left - 8.0).max(200.0);
        let avail_inner_w = (max_pill_w - 2.0 * pill_pad).max(194.0);
        let tab_scale = if raw_inner > avail_inner_w {
            (avail_inner_w - (Tab::ALL.len().saturating_sub(1) as f32) * tab_gap)
                / raw_widths.iter().sum::<f32>()
        } else {
            1.0
        };
        let tab_widths: Vec<f32> = raw_widths
            .iter()
            .map(|w| (w * tab_scale).floor().max(40.0))
            .collect();
        let tabs_inner_w: f32 =
            tab_widths.iter().sum::<f32>() + (Tab::ALL.len().saturating_sub(1) as f32) * tab_gap;
        let nav_pill_r = Rect::from_min_size(
            pos2(tabs_left, cy - 19.0),
            vec2(tabs_inner_w + 2.0 * pill_pad, 38.0),
        );
        p.rect_filled(nav_pill_r, 8.0, WELL);
        p.rect_stroke(
            nav_pill_r,
            8.0,
            Stroke::new(1.0, BORDER),
            StrokeKind::Inside,
        );

        let mut x = nav_pill_r.left() + pill_pad;
        for (idx, t) in Tab::ALL.into_iter().enumerate() {
            let w = tab_widths[idx];
            let tr = Rect::from_min_size(pos2(x, nav_pill_r.top() + pill_pad), vec2(w, 32.0));
            let resp = tab(ui, tr, t.label(), self.tab == t, t.label()).on_hover_text(format!(
                "{} (Ctrl+{})",
                t.label(),
                idx + 1
            ));
            if resp.clicked() {
                self.tab = t;
            }
            x += w + tab_gap;
        }

        // Rightmost utility ghost button: Engine status ("simc", "Sync…", "Scan…", or "Setup").
        let status_resp = ui
            .interact(
                pill_r,
                ui.scope_id().with("engine-dot"),
                egui::Sense::click(),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(if engine_ok {
                "SimulationCraft & Raidbots item data ready — click to manage"
            } else {
                "SimulationCraft or Raidbots item data needs setup — click to configure"
            });
        p.rect_filled(
            pill_r,
            6.0,
            if status_resp.hovered() {
                SURFACE_HI
            } else {
                egui::Color32::TRANSPARENT
            },
        );
        p.rect_stroke(
            pill_r,
            6.0,
            Stroke::new(
                1.0,
                if status_resp.hovered() {
                    BORDER_HI
                } else {
                    BORDER
                },
            ),
            StrokeKind::Inside,
        );
        if status_resp.has_focus() {
            focus_ring(&p, pill_r, 6.0);
        }
        p.circle_filled(pos2(pill_r.left() + 11.0, pill_r.center().y), 3.5, dot_col);
        p.galley(
            pos2(
                pill_r.left() + 20.0,
                pill_r.center().y - label_g.size().y / 2.0,
            ),
            label_g,
            if status_resp.hovered() { INK } else { INK2 },
        );
        if status_resp.clicked() {
            self.tab = Tab::Sim;
            if !engine_ok {
                self.set_setup_expanded(true);
            }
        }

        let on = match self.focus {
            Focus::MPlus => 0,
            Focus::Raid => 1,
            Focus::Both => 2,
        };
        if let Some(i) = segmented(ui, sr, &items, on, "focus") {
            self.set_focus([Focus::MPlus, Focus::Raid, Focus::Both][i]);
        }
        let show_rank_by = !compact
            && match up_pill_w {
                Some(uw) => nav_pill_r.right() + 12.0 + uw + 8.0 + rank_by_w + 10.0 <= sr.left(),
                None => nav_pill_r.right() + 12.0 + rank_by_w + 10.0 <= sr.left(),
            };
        let mut right_anchor = sr.left();
        if show_rank_by {
            let lbl_r = text_at(
                &p,
                pos2(sr.left() - 10.0, sr.center().y),
                Align2::RIGHT_CENTER,
                "RANK BY",
                semi(12.0),
                MUTED,
                90.0,
            );
            right_anchor = lbl_r.left();
        }
        if let (Some(btn), Some(uw)) = (update_btn, up_pill_w) {
            let up_r =
                Rect::from_min_size(pos2(right_anchor - 8.0 - uw, cy - 14.0), vec2(uw, 28.0));
            let sense = if btn.enabled {
                egui::Sense::click()
            } else {
                egui::Sense::hover()
            };
            let mut up_resp = ui
                .interact(up_r, ui.scope_id().with("app-update-pill"), sense)
                .on_hover_text(&btn.tooltip);
            if btn.enabled {
                up_resp = up_resp.on_hover_cursor(egui::CursorIcon::PointingHand);
            }
            let (dot_col, text_col, base_stroke, hover_stroke) = match btn.tone {
                updater::UpdateButtonTone::Accent => {
                    (ORANGE, ORANGE_HI, ORANGE.gamma_multiply(0.7), ORANGE_HI)
                }
                updater::UpdateButtonTone::Success => (WIN, WIN, WIN.gamma_multiply(0.75), WIN),
                updater::UpdateButtonTone::Error => (LOSS, LOSS, LOSS.gamma_multiply(0.75), LOSS),
            };
            let fill = if btn.enabled && up_resp.hovered() {
                SURFACE_HI
            } else {
                egui::Color32::TRANSPARENT
            };
            let stroke_col = if !btn.enabled {
                BORDER
            } else if up_resp.hovered() {
                hover_stroke
            } else {
                base_stroke
            };
            let fg_col = if btn.enabled { text_col } else { MUTED };
            let dot = if btn.enabled {
                dot_col
            } else {
                dot_col.gamma_multiply(0.6)
            };
            p.rect_filled(up_r, 5.0, fill);
            p.rect_stroke(up_r, 5.0, Stroke::new(1.0, stroke_col), StrokeKind::Inside);
            if btn.enabled && up_resp.has_focus() {
                focus_ring(&p, up_r, 5.0);
            }
            p.circle_filled(pos2(up_r.left() + 10.0, up_r.center().y), 3.5, dot);
            let _ = text_at(
                &p,
                pos2(up_r.left() + 18.0, up_r.center().y),
                Align2::LEFT_CENTER,
                &btn.label,
                semi(12.0),
                fg_col,
                UPDATE_BTN_W - 24.0,
            );
            if btn.enabled
                && up_resp.clicked()
                && let Some(action) = btn.action
            {
                match action {
                    updater::UpdateButtonAction::StartDownload
                    | updater::UpdateButtonAction::RetryDownload => {
                        self.start_update_download(ui.ctx());
                    }
                    updater::UpdateButtonAction::InstallNow => {
                        self.confirm_install_update(ui);
                    }
                    updater::UpdateButtonAction::RetryCheck => {
                        self.check_for_updates_manual(ui.ctx());
                    }
                }
            }
        }
    }

    fn rail(&mut self, ui: &mut Ui, r: Rect) {
        let p = ui.painter().clone();
        p.rect_filled(r, 0.0, RAIL);
        p.line_segment([r.left_top(), r.left_bottom()], Stroke::new(1.0, BORDER));
        let Some((name, spec)) = self.cur().map(|c| (c.name(), c.spec())) else {
            return;
        };

        let scroll_bounds = Rect::from_min_max(pos2(r.left() + 1.0, r.top()), r.right_bottom());
        let mut clicked_char: Option<usize> = None;
        let mut copied_ksl: Option<(String, usize)> = None;
        at(ui, scroll_bounds, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("rail_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let avail_w = ui.available_width().max(240.0);
                    let pad = 20.0;
                    let w = (avail_w - 2.0 * pad).max(200.0);

                    let ilvl = self.gear().map(|g| g.report.ilevel).unwrap_or(0.0);
                    let names: Vec<String> = self.chars.iter().map(|c| c.name()).collect();
                    let p_meas = ui.painter().clone();

                    // Pre-measure wrapping character chip rows.
                    let mut chip_positions: Vec<(usize, f32, f32, f32)> = Vec::new();
                    let mut chips_h = 0.0f32;
                    if names.len() > 1 {
                        let mut cx = 0.0f32;
                        let mut cy = 0.0f32;
                        for (i, n) in names.iter().enumerate() {
                            let cw = (p_meas.layout_no_wrap(n.clone(), semi(12.0), INK2).size().x
                                + 16.0)
                                .min(w);
                            if cx > 0.0 && cx + cw > w {
                                cx = 0.0;
                                cy += 28.0;
                            }
                            chip_positions.push((i, cx, cy, cw));
                            cx += cw + 6.0;
                        }
                        chips_h = cy + 32.0;
                    }

                    let baselines_n = self.gear().map(|g| g.report.baselines.len()).unwrap_or(0);
                    let tal_run = self.talents().cloned();
                    let (verdict, detail) =
                        talent_verdict(tal_run.as_ref().map(|t| &t.report), false);
                    let tal_detail_h = {
                        let mut j = egui::text::LayoutJob::single_section(
                            detail.clone(),
                            egui::TextFormat {
                                font_id: body(13.0),
                                color: INK2,
                                ..Default::default()
                            },
                        );
                        j.wrap.max_width = w;
                        p_meas.layout_job(j).size().y
                    };
                    let tal_meta_h = if tal_run.is_some() { 20.0 } else { 0.0 };

                    let active_stages_n = self
                        .gear()
                        .map(|g| {
                            Tag::ALL
                                .iter()
                                .filter(|t| g.run.stages.contains_key(t))
                                .count()
                        })
                        .unwrap_or(0);
                    let stage_errors: Vec<String> = self
                        .gear()
                        .map(|g| g.report.stage_errors.clone())
                        .unwrap_or_default();
                    let stage_err_h: f32 = stage_errors
                        .iter()
                        .map(|e| {
                            let mut j = egui::text::LayoutJob::single_section(
                                e.clone(),
                                egui::TextFormat {
                                    font_id: body(12.0),
                                    color: LOSS,
                                    ..Default::default()
                                },
                            );
                            j.wrap.max_width = w;
                            p_meas.layout_job(j).size().y + 4.0
                        })
                        .sum();

                    let note = if !self.status.is_empty() {
                        format!("{} · v{}", self.status, env!("CARGO_PKG_VERSION"))
                    } else if self.raidbots {
                        format!(
                            "Item names and sources from Raidbots data and candidates.json. · v{}",
                            env!("CARGO_PKG_VERSION")
                        )
                    } else {
                        format!(
                            "Item names from candidates.json. · v{}",
                            env!("CARGO_PKG_VERSION")
                        )
                    };
                    let note_galley = {
                        let mut j = egui::text::LayoutJob::single_section(
                            note,
                            egui::TextFormat {
                                font_id: body(12.0),
                                color: MUTED,
                                ..Default::default()
                            },
                        );
                        j.wrap.max_width = w;
                        p_meas.layout_job(j)
                    };

                    let content_h = 14.0
                        + 34.0
                        + 24.0
                        + chips_h
                        + 4.0
                        + (baselines_n as f32) * 24.0
                        + 10.0
                        + 16.0
                        + 128.0
                        + 18.0
                        + 16.0
                        + 26.0
                        + tal_meta_h
                        + 22.0
                        + tal_detail_h
                        + 16.0
                        + 16.0
                        + 26.0
                        + if self.gear().is_some() {
                            26.0 + (active_stages_n as f32) * 24.0 + stage_err_h
                        } else {
                            0.0
                        }
                        + 24.0
                        + note_galley.size().y
                        + 16.0;
                    let total_h = content_h.max(scroll_bounds.height());
                    let (canvas, _) =
                        ui.allocate_exact_size(vec2(avail_w, total_h), egui::Sense::hover());
                    let p = ui.painter().clone();
                    let x = canvas.left() + pad;
                    let right = canvas.right() - pad;
                    let mut y = canvas.top() + 14.0;

                    // Character.
                    text_at(
                        &p,
                        pos2(x, y),
                        Align2::LEFT_TOP,
                        &name,
                        display(24.0),
                        spec_color(&spec),
                        w,
                    );
                    y += 34.0;
                    let line = if ilvl > 0.0 {
                        format!("{spec} · ilvl {ilvl:.0}")
                    } else {
                        spec.clone()
                    };
                    text_at(&p, pos2(x, y), Align2::LEFT_TOP, &line, body(14.0), INK2, w);
                    y += 24.0;
                    if !chip_positions.is_empty() {
                        for (i, cx, cy, cw) in &chip_positions {
                            let n = &names[*i];
                            let cr = Rect::from_min_size(pos2(x + *cx, y + *cy), vec2(*cw, 22.0));
                            let on = *i == self.char_idx;
                            let resp = ui
                                .interact(
                                    cr,
                                    ui.scope_id().with(("char", *i)),
                                    egui::Sense::click(),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand);
                            p.rect_filled(cr, 3.0, if on { SURFACE2 } else { WELL });
                            p.rect_stroke(
                                cr,
                                3.0,
                                Stroke::new(1.0, if on { BORDER_HI } else { BORDER }),
                                StrokeKind::Inside,
                            );
                            if resp.has_focus() {
                                focus_ring(&p, cr, 3.0);
                            }
                            text_at(
                                &p,
                                cr.center(),
                                Align2::CENTER_CENTER,
                                n,
                                semi(12.0),
                                if on {
                                    INK
                                } else if resp.hovered() {
                                    INK2
                                } else {
                                    MUTED
                                },
                                cr.width() - 8.0,
                            );
                            if resp.clicked() {
                                clicked_char = Some(*i);
                            }
                        }
                        y += chips_h;
                    }

                    // Baselines of the active gear run (tabular right-aligned DPS column).
                    y += 4.0;
                    if let Some(g) = self.gear() {
                        let max_err_w = g
                            .report
                            .baselines
                            .values()
                            .map(|b| {
                                p.layout_no_wrap(
                                    format!("±{}", thousands(b.err)),
                                    mono(12.0),
                                    MUTED,
                                )
                                .size()
                                .x
                            })
                            .fold(40.0f32, f32::max)
                            .min(64.0);
                        let dps_right = right - max_err_w - 8.0;
                        for (t, b) in &g.report.baselines {
                            text_at(
                                &p,
                                pos2(x, y + 9.0),
                                Align2::LEFT_CENTER,
                                t.long(),
                                body(14.0),
                                INK2,
                                (dps_right - x - 76.0).max(80.0),
                            );
                            text_at(
                                &p,
                                pos2(right, y + 9.0),
                                Align2::RIGHT_CENTER,
                                &format!("±{}", thousands(b.err)),
                                mono(12.0),
                                MUTED,
                                max_err_w + 4.0,
                            );
                            text_at(
                                &p,
                                pos2(dps_right, y + 9.0),
                                Align2::RIGHT_CENTER,
                                &thousands(b.mean),
                                monob(14.0),
                                INK,
                                120.0,
                            );
                            y += 24.0;
                        }
                    }
                    y += 10.0;
                    p.line_segment(
                        [pos2(canvas.left(), y), pos2(canvas.right(), y)],
                        Stroke::new(1.0, BORDER),
                    );

                    // KeystoneLoot box (neutral SURFACE card with 1px BORDER; COPY STRING is sole solid ORANGE CTA).
                    y += 16.0;
                    let ksl = self.ksl();
                    let n_targets = ksl.as_ref().map(|k| k.1).unwrap_or(0);
                    let box_r = Rect::from_min_size(pos2(x - 6.0, y), vec2(w + 12.0, 128.0));
                    p.rect_filled(box_r, 10.0, SURFACE);
                    p.rect_stroke(box_r, 10.0, Stroke::new(1.0, BORDER), StrokeKind::Inside);
                    let ksl_pad = 12.0;
                    let ksl_in_left = box_r.left() + ksl_pad;
                    let ksl_in_right = box_r.right() - ksl_pad;
                    let ksl_in_w = box_r.width() - 2.0 * ksl_pad;
                    p.galley(
                        pos2(ksl_in_left, y + 12.0),
                        p.layout_job(job("KEYSTONELOOT", display(12.0), INK, 1.4)),
                        INK,
                    );
                    text_at(
                        &p,
                        pos2(ksl_in_right, y + 20.0),
                        Align2::RIGHT_CENTER,
                        &format!(
                            "{n_targets} target{}",
                            if n_targets == 1 { "" } else { "s" }
                        ),
                        body(13.0),
                        INK2,
                        100.0,
                    );
                    let btn =
                        Rect::from_min_size(pos2(ksl_in_left, y + 38.0), vec2(ksl_in_w, 40.0));
                    let enabled = ksl.is_ok();
                    let resp = ui
                        .interact(btn, ui.scope_id().with("copy-ksl"), egui::Sense::click())
                        .on_hover_cursor(if enabled {
                            egui::CursorIcon::PointingHand
                        } else {
                            egui::CursorIcon::NotAllowed
                        })
                        .on_hover_text("Copy KeystoneLoot import string (Ctrl+Shift+C)");
                    let fill = if !enabled {
                        SURFACE2
                    } else if resp.hovered() {
                        ORANGE_HI
                    } else {
                        ORANGE
                    };
                    p.rect_filled(btn, 6.0, fill);
                    if resp.has_focus() {
                        focus_ring(&p, btn, 6.0);
                    }
                    let lbl_g = p.layout_job(job(
                        if enabled { "COPY STRING" } else { "NO TARGETS" },
                        display(14.0),
                        if enabled { WELL } else { MUTED },
                        1.4,
                    ));
                    p.galley(btn.center() - lbl_g.size() / 2.0, lbl_g, WELL);
                    let preview = match &ksl {
                        Ok((s, _)) => s.clone(),
                        Err(e) => e.clone(),
                    };
                    text_at(
                        &p,
                        pos2(ksl_in_left, y + 104.0),
                        Align2::LEFT_CENTER,
                        &preview,
                        mono(12.0),
                        INK2,
                        ksl_in_w,
                    );
                    if resp.clicked()
                        && let Ok((s, n)) = ksl
                    {
                        copied_ksl = Some((s, n));
                    }
                    y = box_r.bottom() + 18.0;
                    p.line_segment(
                        [pos2(canvas.left(), y), pos2(canvas.right(), y)],
                        Stroke::new(1.0, BORDER),
                    );

                    // Talents verdict (with run ID & date so separate-run provenance is explicit).
                    y += 16.0;
                    heading(&p, pos2(x, y), "TALENTS", INK);
                    y += 26.0;
                    if let Some(tr) = &tal_run {
                        text_at(
                            &p,
                            pos2(x, y),
                            Align2::LEFT_TOP,
                            &format!("{} · {}", tr.run.id, ymd(tr.run.modified)),
                            mono(12.0),
                            MUTED,
                            w,
                        );
                        y += 20.0;
                    }
                    text_at(
                        &p,
                        pos2(x, y),
                        Align2::LEFT_TOP,
                        &verdict,
                        semi(14.0),
                        INK,
                        w,
                    );
                    y += 22.0;
                    let h = paragraph(&p, pos2(x, y), w, &[(&detail, body(13.0), INK2)]);
                    y += h + 16.0;
                    p.line_segment(
                        [pos2(canvas.left(), y), pos2(canvas.right(), y)],
                        Stroke::new(1.0, BORDER),
                    );

                    // Active run.
                    y += 16.0;
                    heading(&p, pos2(x, y), "ACTIVE RUN", INK);
                    y += 26.0;
                    if let Some(g) = self.gear() {
                        let line =
                            format!("{} · {} · {} sets", g.run.id, ymd(g.run.modified), g.sets());
                        text_at(&p, pos2(x, y), Align2::LEFT_TOP, &line, semi(14.0), INK, w);
                        y += 26.0;
                        for t in Tag::ALL {
                            if !g.run.stages.contains_key(&t) {
                                continue;
                            }
                            text_at(
                                &p,
                                pos2(x, y),
                                Align2::LEFT_TOP,
                                t.long(),
                                body(14.0),
                                INK2,
                                w - 50.0,
                            );
                            text_at(
                                &p,
                                pos2(right, y),
                                Align2::RIGHT_TOP,
                                "done",
                                semi(13.0),
                                WIN,
                                50.0,
                            );
                            y += 24.0;
                        }
                        for e in &stage_errors {
                            let h = paragraph(&p, pos2(x, y), w, &[(e, body(12.0), LOSS)]);
                            y += h + 4.0;
                        }
                    }

                    // Footer pinned at bottom of canvas when space allows, else placed cleanly below Active Run.
                    let footer_y = (canvas.bottom() - 16.0 - note_galley.size().y).max(y + 18.0);
                    p.galley(pos2(x, footer_y), note_galley, MUTED);
                });
        });

        if let Some(i) = clicked_char {
            self.select_char(i);
        }
        if let Some((s, n)) = copied_ksl {
            ui.ctx().copy_text(s);
            self.toast(ui, format!("Copied KeystoneLoot string with {n} items"));
        }
    }

    fn draw_toast(&mut self, ui: &mut Ui, main: Rect) {
        let now = ui.input(|i| i.time);
        let Some((t, at_t, is_warning)) = &self.toast else {
            return;
        };
        let duration = if *is_warning { 6.5 } else { 2.2 };
        if now - at_t > duration {
            self.toast = None;
            return;
        }
        let p = ui.painter();
        let max_w = (main.width() - 80.0).clamp(240.0, 680.0);
        let g = if *is_warning {
            let mut j = egui::text::LayoutJob::single_section(
                t.clone(),
                egui::TextFormat {
                    font_id: semi(13.0),
                    color: INK,
                    ..Default::default()
                },
            );
            j.wrap.max_width = max_w;
            p.layout_job(j)
        } else {
            p.layout_no_wrap(t.clone(), semi(14.0), INK)
        };
        let pad_y = if *is_warning { 18.0 } else { 16.0 };
        let r = Rect::from_center_size(
            pos2(main.center().x, main.bottom() - (g.size().y / 2.0 + 26.0)),
            g.size() + vec2(28.0, pad_y),
        );
        p.rect_filled(r, 5.0, SURFACE2);
        p.rect_stroke(
            r,
            5.0,
            Stroke::new(1.0, if *is_warning { GOLD } else { WIN_BORDER }),
            StrokeKind::Inside,
        );
        p.galley(r.center() - g.size() / 2.0, g, INK);
        ui.ctx().request_repaint();
    }

    fn screenshot(&mut self, ctx: &egui::Context) {
        let ready =
            self.state.loaded && (self.state.raidbots || self.frames > 900) && self.frames > 20;
        let Some(s) = &mut self.shot else { return };
        if ready && !s.requested {
            s.requested = true;
            let path = s.path.clone();
            let done = s.done.clone();
            let c2 = ctx.clone();
            ctx.request_screenshot(move |img| {
                save_png(&path, &img);
                done.store(true, Ordering::Release);
                c2.request_repaint();
            });
        }
        if s.done.load(Ordering::Acquire) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        ctx.request_repaint();
    }
}

/// One-line talent verdict and its detail sentence.
pub fn talent_verdict(rep: Option<&Report>, on_talents_page: bool) -> (String, String) {
    let Some(rep) = rep else {
        return (
            "No talent sim yet".into(),
            "Sim your saved loadouts as profilesets to compare them here.".into(),
        );
    };
    if let Some(b) = rank::best_talents(rep)
        && let Some(s) = b.score
    {
        let tradeoff = if rep.focus == Focus::Both {
            let mplus_tag = [Tag::Route, Tag::Slice, Tag::T5, Tag::T8, Tag::T3, Tag::T2]
                .into_iter()
                .find(|t| b.deltas.contains_key(t));
            let mut losses = Vec::new();
            if let Some(mt) = mplus_tag
                && let Some(d) = b.deltas.get(&mt)
                && !d.noise()
                && d.pct < 0.0
            {
                losses.push(format!("{} on {}", gain_text(d.pct), mt.long()));
            }
            if let Some(d) = b.deltas.get(&Tag::T1)
                && !d.noise()
                && d.pct < 0.0
            {
                losses.push(format!("{} on 1 Target", gain_text(d.pct)));
            }
            if losses.is_empty() {
                String::new()
            } else {
                format!(" Trade-off: {}.", losses.join(", "))
            }
        } else {
            String::new()
        };
        let detail = if on_talents_page {
            format!(
                "{} for {} focus against your current build.{tradeoff}",
                gain_text(s.pct),
                rep.focus.label()
            )
        } else {
            format!(
                "{} for {} focus against your current build.{tradeoff} Copy it on the Talents page.",
                gain_text(s.pct),
                rep.focus.label()
            )
        };
        return (format!("Switch to {}", b.title), detail);
    }
    let n = rep.rows.iter().filter(|r| r.noise()).count();
    (
        "Keep current build".into(),
        format!(
            "None of the {} builds tested beats it for {}; {n} are within noise.",
            rep.rows.len(),
            rep.focus.label()
        ),
    )
}

fn save_png(path: &std::path::Path, img: &egui::ColorImage) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let Ok(file) = std::fs::File::create(path) else {
        return;
    };
    let mut enc = png::Encoder::new(
        std::io::BufWriter::new(file),
        img.width() as u32,
        img.height() as u32,
    );
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let bytes: Vec<u8> = img
        .pixels()
        .iter()
        .flat_map(|c| [c.r(), c.g(), c.b(), 255])
        .collect();
    if let Ok(mut w) = enc.write_header() {
        let _ = w.write_image_data(&bytes);
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;
    use crate::model::CharData;
    use crate::updater::{ReleaseInfo, SemVer, UpdatePhase};
    use engine::rank::{Delta, Origin, Row, RunKind};
    use std::collections::BTreeMap;

    impl App {
        pub(crate) fn for_test() -> App {
            App {
                state: WorkspaceState::default(),
                toast: None,
                shot: None,
                brand_icon: None,
                frames: 0,
            }
        }
    }

    fn for_layout_test() -> App {
        App::for_test()
    }

    fn talent_row(title: &str, score: Option<Delta>, deltas: &[(Tag, Delta)]) -> Row {
        Row {
            name: title.to_string(),
            title: title.to_string(),
            subtitle: String::new(),
            slot: None,
            items: Vec::new(),
            info: None,
            origin: Origin::Talent,
            talents: Some("C4P_TEST_TALENT".into()),
            deltas: deltas.iter().copied().collect(),
            score,
            mapped: true,
            replaces: None,
            item_id: None,
        }
    }

    fn talent_report(focus: Focus, rows: Vec<Row>) -> Report {
        Report {
            run_id: "talents".into(),
            kind: RunKind::Talents,
            player: "Nemreaper".into(),
            spec: "Subtlety".into(),
            talents: "C4P_BASE".into(),
            ilevel: 334.0,
            baselines: BTreeMap::new(),
            scale_factors: BTreeMap::new(),
            equipped: Vec::new(),
            rows,
            focus,
            stage_errors: Vec::new(),
        }
    }

    #[test]
    fn talent_verdict_covers_none_keep_switch_and_tradeoff_branches() {
        let (v, d) = talent_verdict(None, false);
        assert_eq!(v, "No talent sim yet");
        assert!(d.contains("profilesets"));

        // Keep current build when no candidate has a real positive gain.
        let keep_rep = talent_report(
            Focus::MPlus,
            vec![
                talent_row(
                    "Build A",
                    Some(Delta {
                        pct: 0.04,
                        err: 0.05,
                        dps: 120.0,
                    }),
                    &[],
                ),
                talent_row(
                    "Build B",
                    Some(Delta {
                        pct: -0.80,
                        err: 0.05,
                        dps: -2400.0,
                    }),
                    &[],
                ),
            ],
        );
        let (v, d) = talent_verdict(Some(&keep_rep), false);
        assert_eq!(v, "Keep current build");
        assert!(d.contains("2 builds tested"));
        assert!(d.contains("for M+"));
        assert!(d.contains("1 are within noise"));

        // Winner on M+ focus: off-page vs on-page detail copy.
        let win_mplus = talent_report(
            Focus::MPlus,
            vec![talent_row(
                "Trickster Cleave",
                Some(Delta {
                    pct: 1.45,
                    err: 0.08,
                    dps: 4500.0,
                }),
                &[(
                    Tag::Route,
                    Delta {
                        pct: 1.45,
                        err: 0.08,
                        dps: 4500.0,
                    },
                )],
            )],
        );
        let (v, d_rail) = talent_verdict(Some(&win_mplus), false);
        assert_eq!(v, "Switch to Trickster Cleave");
        assert!(d_rail.contains("+1.45% for M+ focus"));
        assert!(d_rail.contains("Copy it on the Talents page."));
        assert!(!d_rail.contains("Trade-off:"));

        let (_, d_page) = talent_verdict(Some(&win_mplus), true);
        assert!(d_page.contains("+1.45% for M+ focus"));
        assert!(!d_page.contains("Copy it on the Talents page."));

        // Focus::Both with zero significant losses emits no trade-off sentence.
        let both_clean = talent_report(
            Focus::Both,
            vec![talent_row(
                "Balanced Build",
                Some(Delta {
                    pct: 1.10,
                    err: 0.05,
                    dps: 3200.0,
                }),
                &[
                    (
                        Tag::Route,
                        Delta {
                            pct: 2.25,
                            err: 0.06,
                            dps: 6500.0,
                        },
                    ),
                    (
                        Tag::T1,
                        Delta {
                            pct: -0.05,
                            err: 0.05,
                            dps: -100.0,
                        },
                    ),
                ],
            )],
        );
        let (_, d_clean) = talent_verdict(Some(&both_clean), true);
        assert!(!d_clean.contains("Trade-off:"));

        // Focus::Both with significant 1T trade-off.
        let both_t1_loss = talent_report(
            Focus::Both,
            vec![talent_row(
                "AoE Specialist",
                Some(Delta {
                    pct: 1.50,
                    err: 0.06,
                    dps: 4100.0,
                }),
                &[
                    (
                        Tag::Route,
                        Delta {
                            pct: 3.60,
                            err: 0.06,
                            dps: 9900.0,
                        },
                    ),
                    (
                        Tag::T1,
                        Delta {
                            pct: -0.60,
                            err: 0.06,
                            dps: -1700.0,
                        },
                    ),
                ],
            )],
        );
        let (_, d_t1) = talent_verdict(Some(&both_t1_loss), true);
        assert!(
            d_t1.contains("Trade-off: −0.60% on 1 Target."),
            "unexpected detail: {d_t1}"
        );

        // Focus::Both with significant M+ trade-off (falls back to T5 when Route/Slice absent).
        let both_mplus_loss = talent_report(
            Focus::Both,
            vec![talent_row(
                "ST Specialist",
                Some(Delta {
                    pct: 1.20,
                    err: 0.05,
                    dps: 3400.0,
                }),
                &[
                    (
                        Tag::T5,
                        Delta {
                            pct: -0.75,
                            err: 0.06,
                            dps: -2100.0,
                        },
                    ),
                    (
                        Tag::T1,
                        Delta {
                            pct: 3.15,
                            err: 0.05,
                            dps: 8900.0,
                        },
                    ),
                ],
            )],
        );
        let (_, d_mp) = talent_verdict(Some(&both_mplus_loss), false);
        assert!(
            d_mp.contains("Trade-off: −0.75% on 5 Target."),
            "unexpected detail: {d_mp}"
        );
        assert!(d_mp.contains("Copy it on the Talents page."));

        // Focus::Both with both M+ and 1T significant losses formats comma-joined trade-offs.
        let both_dual_loss = talent_report(
            Focus::Both,
            vec![talent_row(
                "Synthetic Tradeoff",
                Some(Delta {
                    pct: 0.80,
                    err: 0.05,
                    dps: 2000.0,
                }),
                &[
                    (
                        Tag::Slice,
                        Delta {
                            pct: -0.40,
                            err: 0.05,
                            dps: -1000.0,
                        },
                    ),
                    (
                        Tag::T1,
                        Delta {
                            pct: -0.35,
                            err: 0.05,
                            dps: -900.0,
                        },
                    ),
                ],
            )],
        );
        let (_, d_dual) = talent_verdict(Some(&both_dual_loss), true);
        assert!(
            d_dual.contains("Trade-off: −0.40% on Dungeon Slice, −0.35% on 1 Target."),
            "unexpected detail: {d_dual}"
        );
    }

    fn collect_texts_from_shapes(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
        fn collect(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                egui::Shape::Vec(children) => {
                    for ch in children {
                        collect(ch, out);
                    }
                }
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for cs in shapes {
            collect(&cs.shape, &mut texts);
        }
        texts
    }

    #[test]
    fn stationary_top_bar_update_button_triggers_in_place_update_with_no_dropdown_or_github_link() {
        let ctx = egui::Context::default();
        install(&ctx);
        let mut app = for_layout_test();
        let release = ReleaseInfo {
            version: SemVer::parse_strict("0.5.0").unwrap(),
            tag: "v0.5.0".into(),
            summary: "Faster local sim runner and updated Raidbots parser.".into(),
            assets: Vec::new(),
        };
        app.updater.last_known_release = Some(release.clone());
        app.updater.phase = UpdatePhase::Available(release.clone());

        let screen = Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0));
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                app.run_ui_for_test(ui);
            },
        );
        let texts = collect_texts_from_shapes(&out.shapes);
        out.textures_delta.clear();

        assert!(
            texts.iter().any(|t| t == "Update v0.5.0"),
            "top bar must render stationary Update v0.5.0 button: {texts:?}"
        );
        assert!(
            !texts
                .iter()
                .any(|t| t.to_ascii_lowercase().contains("github")),
            "stationary update UI must not render any GitHub option: {texts:?}"
        );

        // Locate the rendered "Update v0.5.0" text position and click it directly.
        let mut click_pos = None;
        fn find_label_pos(shape: &egui::Shape, target: &str) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(ts) if ts.galley.job.text == target => {
                    Some(ts.pos + ts.galley.size() * 0.5)
                }
                egui::Shape::Vec(children) => {
                    children.iter().find_map(|c| find_label_pos(c, target))
                }
                _ => None,
            }
        }
        for cs in &out.shapes {
            if let Some(pos) = find_label_pos(&cs.shape, "Update v0.5.0") {
                click_pos = Some(pos);
                break;
            }
        }
        let pos = click_pos.expect("must find Update v0.5.0 button center");
        assert!(
            pos.y < TOP_H,
            "stationary Update button must stay inside 52px top bar (y={:.1})",
            pos.y
        );

        // Simulate pointer press + release on the stationary Update button.
        for pressed in [true, false] {
            let mut click_out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events: vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                },
                |ui| {
                    app.run_ui_for_test(ui);
                },
            );
            click_out.textures_delta.clear();
        }

        // Clicking directly starts the in-place download + auto-install flow (no dropdown).
        assert!(
            matches!(app.updater.phase, UpdatePhase::Downloading { .. }),
            "clicking stationary Update button must immediately start in-place download, got {:?}",
            app.updater.phase
        );
        assert!(
            app.updater.auto_install_when_ready,
            "clicking stationary Update button must arm auto-install once staged"
        );

        // Next frame renders the stationary in-place update state with no dropdown or GitHub link.
        // On Windows (while the download thread is in flight) this stays Downloading -> "Updating…".
        // On macOS CI runners executing outside a `.app` bundle, `resolve_macos_bundle` fails
        // immediately without network I/O, transitioning to a retryable DownloadOrInstall Error ->
        // stationary "Retry update". Both outcomes stay strictly in-place.
        let mut busy_out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                app.run_ui_for_test(ui);
            },
        );
        let busy_texts = collect_texts_from_shapes(&busy_out.shapes);
        busy_out.textures_delta.clear();
        assert!(
            !busy_texts
                .iter()
                .any(|t| t.to_ascii_lowercase().contains("github")),
            "post-click update UI must never render any GitHub option: {busy_texts:?}"
        );
        match &app.updater.phase {
            UpdatePhase::Downloading { .. } => {
                assert!(
                    busy_texts.iter().any(|t| t == updater::copy::BTN_UPDATING),
                    "in-progress update must render stationary Updating… button: {busy_texts:?}"
                );
            }
            UpdatePhase::Error {
                message,
                kind: updater::UpdateErrorKind::DownloadOrInstall,
                retryable: true,
                ..
            } => {
                #[cfg(target_os = "macos")]
                assert!(
                    message.contains(".app bundle"),
                    "macOS non-bundle immediate failure must explain `.app bundle` requirement, got: {message}"
                );
                let _ = message;
                assert!(
                    busy_texts
                        .iter()
                        .any(|t| t == updater::copy::BTN_RETRY_UPDATE),
                    "retryable download/install error must render stationary Retry update button: {busy_texts:?}"
                );
            }
            other => panic!(
                "unexpected phase after clicking stationary Update button: {other:?} (texts: {busy_texts:?})"
            ),
        }

        // Explicitly verify stationary Downloading ("Updating…") and Installing ("Installing…")
        // rendering deterministically on all platforms with no background thread race and no GitHub links.
        for (phase, expected_label) in [
            (
                UpdatePhase::Downloading {
                    release: release.clone(),
                    progress: crate::self_update::DownloadProgress {
                        downloaded_bytes: 512,
                        total_bytes: Some(1024),
                    },
                },
                updater::copy::BTN_UPDATING,
            ),
            (
                UpdatePhase::Installing { release },
                updater::copy::BTN_INSTALLING,
            ),
        ] {
            let mut render_app = for_layout_test();
            render_app.updater.phase = phase;
            let mut state_out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    render_app.run_ui_for_test(ui);
                },
            );
            let state_texts = collect_texts_from_shapes(&state_out.shapes);
            state_out.textures_delta.clear();
            assert!(
                state_texts.iter().any(|t| t == expected_label),
                "stationary update button must render '{expected_label}': {state_texts:?}"
            );
            assert!(
                !state_texts
                    .iter()
                    .any(|t| t.to_ascii_lowercase().contains("github")),
                "stationary update state '{expected_label}' must never render any GitHub option: {state_texts:?}"
            );
        }
    }

    #[test]
    fn deferred_install_paints_installing_one_frame_before_synchronous_swap() {
        let ctx = egui::Context::default();
        install(&ctx);
        let mut app = for_layout_test();
        let release = ReleaseInfo {
            version: SemVer::parse_strict("0.9.0").unwrap(),
            tag: "v0.9.0".into(),
            summary: "Deferred install paint check.".into(),
            assets: Vec::new(),
        };
        app.updater.last_known_release = Some(release.clone());
        app.updater.auto_install_when_ready = true;
        app.updater.phase = UpdatePhase::ReadyToInstall {
            release,
            staged: crate::self_update::StagedUpdate {
                version: "0.9.0".into(),
                sha256_hex: "a".repeat(64),
                zip_path: PathBuf::from("nonexistent_staged_update.zip"),
                staging_dir: PathBuf::from("nonexistent_staging"),
                install_target: PathBuf::from("NemSimCoach.exe"),
                companions_to_swap: vec!["simcoach.exe".into()],
            },
        };

        let screen = Rect::from_min_size(pos2(0.0, 0.0), vec2(1180.0, 720.0));
        // Frame 1: auto_install_when_ready latches install_in_progress and paints "Installing…"
        // without running the synchronous swap yet.
        let mut f1 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                app.run_ui_for_test(ui);
            },
        );
        let f1_texts = collect_texts_from_shapes(&f1.shapes);
        f1.textures_delta.clear();
        assert!(
            matches!(app.updater.phase, UpdatePhase::Installing { .. }),
            "Frame 1 must stay in UpdatePhase::Installing so the label paints: {:?}",
            app.updater.phase
        );
        assert!(
            app.install_in_progress,
            "Frame 1 must hold install_in_progress latch"
        );
        assert!(
            app.updater
                .pending_install
                .as_ref()
                .is_some_and(|p| p.painted_once),
            "Frame 1 must mark pending_install as painted_once"
        );
        assert!(
            f1_texts.iter().any(|t| t == updater::copy::BTN_INSTALLING),
            "Frame 1 must visibly paint Installing… on the stationary button: {f1_texts:?}"
        );

        // Frame 2: executes the deferred swap (which fails cleanly here on missing zip and sets Error).
        let mut f2 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                app.run_ui_for_test(ui);
            },
        );
        f2.textures_delta.clear();
        assert!(
            app.updater.pending_install.is_none(),
            "Frame 2 must consume pending_install"
        );
        assert!(
            matches!(
                app.updater.phase,
                UpdatePhase::Error {
                    kind: updater::UpdateErrorKind::DownloadOrInstall,
                    retryable: true,
                    ..
                }
            ),
            "Frame 2 must execute the swap and surface error on missing staged zip: {:?}",
            app.updater.phase
        );
    }

    #[test]
    fn stationary_update_button_bounds_never_shift_and_long_semver_never_overlaps_tabs() {
        let ctx = egui::Context::default();
        install(&ctx);
        let screen = Rect::from_min_size(pos2(0.0, 0.0), vec2(1180.0, 720.0));

        fn find_rect_near_y(
            shapes: &[egui::epaint::ClippedShape],
            target_text: &str,
        ) -> Option<Rect> {
            fn find_text(shape: &egui::Shape, target: &str) -> Option<Rect> {
                match shape {
                    egui::Shape::Text(ts) if ts.galley.job.text == target => {
                        Some(Rect::from_min_size(ts.pos, ts.galley.size()))
                    }
                    egui::Shape::Vec(children) => {
                        children.iter().find_map(|c| find_text(c, target))
                    }
                    _ => None,
                }
            }
            for cs in shapes {
                if let Some(r) = find_text(&cs.shape, target_text) {
                    return Some(r);
                }
            }
            None
        }

        let short_rel = ReleaseInfo {
            version: SemVer::parse_strict("1.2.3").unwrap(),
            tag: "v1.2.3".into(),
            summary: "Short tag".into(),
            assets: Vec::new(),
        };
        let long_rel = ReleaseInfo {
            version: SemVer {
                major: u64::MAX,
                minor: u64::MAX,
                patch: u64::MAX,
            },
            tag: format!("v{}.{}.{}", u64::MAX, u64::MAX, u64::MAX),
            summary: "Max u64 SemVer".into(),
            assets: Vec::new(),
        };

        // Measure left X of the Update button label across states at 1180px.
        let mut label_lefts = Vec::new();
        for (phase, expected_prefix) in [
            (UpdatePhase::Available(short_rel.clone()), "Update v1.2.3"),
            (
                UpdatePhase::Downloading {
                    release: short_rel.clone(),
                    progress: crate::self_update::DownloadProgress {
                        downloaded_bytes: 100,
                        total_bytes: Some(200),
                    },
                },
                updater::copy::BTN_UPDATING,
            ),
            (
                UpdatePhase::Installing {
                    release: short_rel.clone(),
                },
                updater::copy::BTN_INSTALLING,
            ),
            (
                UpdatePhase::Error {
                    message: "Transient".into(),
                    details: None,
                    kind: updater::UpdateErrorKind::DownloadOrInstall,
                    retryable: true,
                },
                updater::copy::BTN_RETRY_UPDATE,
            ),
        ] {
            let mut app = for_layout_test();
            app.updater.phase = phase;
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| app.run_ui_for_test(ui),
            );
            let r = find_rect_near_y(&out.shapes, expected_prefix)
                .unwrap_or_else(|| panic!("expected label '{expected_prefix}'"));
            out.textures_delta.clear();
            label_lefts.push(r.left());
        }
        let first_x = label_lefts[0];
        for x in &label_lefts[1..] {
            assert!(
                (*x - first_x).abs() < 0.5,
                "stationary update button must not shift horizontally across states: {label_lefts:?}"
            );
        }

        // Long u64::MAX SemVer tag at 1180px must not cause Weekly Plan / Sim & Import overlap.
        let mut app = for_layout_test();
        app.updater.phase = UpdatePhase::Available(long_rel);
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| app.run_ui_for_test(ui),
        );
        let sim_r = find_rect_near_y(&out.shapes, "Sim & Import").expect("Sim & Import tab");
        let wp_r = find_rect_near_y(&out.shapes, "Weekly Plan").expect("Weekly Plan tab");
        out.textures_delta.clear();
        assert!(
            sim_r.right() < wp_r.left(),
            "Sim & Import ({sim_r:?}) must not overlap Weekly Plan ({wp_r:?}) even for max-u64 SemVer"
        );
    }

    #[test]
    fn tab_parse_accepts_farm_shorthand_and_setup_banner_measures_unclipped_height() {
        assert_eq!(Tab::ALL.len(), 7);
        assert_eq!(Tab::parse("farm"), Some(Tab::Farm));
        assert_eq!(Tab::parse("farmtargets"), Some(Tab::Farm));
        assert_eq!(Tab::parse("sim"), Some(Tab::Sim));
        assert_eq!(Tab::parse("weeklyplan"), Some(Tab::WeeklyPlan));
        assert_eq!(Tab::parse("weekly-plan"), Some(Tab::WeeklyPlan));
        assert_eq!(Tab::parse("Weekly Plan"), Some(Tab::WeeklyPlan));

        let ctx = egui::Context::default();
        install(&ctx);
        let mut app = for_layout_test();
        app.chars.push(CharData {
            key: "rogue/sub".into(),
            dir: PathBuf::new(),
            runs: Vec::new(),
        });
        let mut banner_h = 0.0;
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1180.0, 720.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default()
                .frame(Frame::new().fill(BG))
                .show(ui, |ui| {
                    let bounds = Rect::from_min_size(pos2(20.0, 60.0), vec2(824.0, 640.0));
                    banner_h = at(ui, bounds, |ui| sim_view::draw_setup_banner(&mut app, ui));
                });
        });
        out.textures_delta.clear();
        assert!(
            (40.0..=80.0).contains(&banner_h),
            "setup banner should return its unclipped measured height, got {banner_h:.1}px"
        );
    }

    #[test]
    fn top_bar_chrome_is_52px_and_embeds_real_emerald_png_brand_icon() {
        assert_eq!(TOP_H, 52.0, "Nem Desktop Suite top bar height must be 52px");
        assert_eq!(
            BRAND_ICON_SIZE, 28.0,
            "Nem Desktop Suite top-left brand icon must be 28x28px"
        );
        assert!(
            BRAND_ICON_PNG.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
            "embedded brand icon must be a real PNG asset"
        );

        let img = brand_icon_image();
        assert_eq!(img.width(), 256);
        assert_eq!(img.height(), 256);
        assert!(
            img.pixels().iter().any(|px| px.a() > 0),
            "brand icon must contain visible pixels"
        );
        assert!(
            img.pixels()
                .iter()
                .any(|px| px.g() > 140 && px.g() > px.r().saturating_add(40) && px.g() > px.b()),
            "brand icon must contain Emerald accent pixels"
        );

        // Headless shell renders the 52px top bar with the embedded PNG icon and Nem Sim Coach title.
        let ctx = egui::Context::default();
        install(&ctx);
        let mut app = for_layout_test();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1180.0, 720.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            app.run_ui_for_test(ui);
        });
        out.textures_delta.clear();
        assert!(
            app.brand_icon.is_some(),
            "top_bar must upload the real PNG brand icon texture"
        );
        let mut texts = Vec::new();
        fn collect(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                egui::Shape::Vec(children) => {
                    for ch in children {
                        collect(ch, out);
                    }
                }
                _ => {}
            }
        }
        for cs in &out.shapes {
            collect(&cs.shape, &mut texts);
        }
        assert!(
            texts.iter().any(|t| t == "Nem ") && texts.iter().any(|t| t == "Sim Coach"),
            "top_bar must render the split 'Nem ' + 'Sim Coach' wordmark in the brand lockup"
        );
    }
}
