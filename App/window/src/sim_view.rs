//! Wave 2 `Sim & Import` tab: Engine & Data Setup card + 2-tab Run Local Sim / Import Raidbots workspace.
use crate::app::{App, spec_color};
use crate::draw::*;
use crate::engine_mgr::{DataState, SimcState, copy};
use crate::raidbots_import;
use crate::sim_runner::{self, DropTrack, ParsedSimc, SimType};
use crate::theme::*;
use crate::updater::{self, UpdatePhase};
use eframe::egui::{
    self, Color32, CornerRadius, Frame, Margin, RichText, Stroke, Ui, vec2,
};
use engine::simc_json::Tag;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum InputTab {
    #[default]
    LocalSim,
    ImportRaidbots,
}

#[derive(Clone, Debug)]
pub struct InlineError {
    pub message: String,
    pub details: Option<String>,
    pub kind: ErrorKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    Download,
    MissingSimc,
    SimProcess,
    RaidbotsFetch,
    LocalJson,
}

#[derive(Clone, Debug)]
pub struct DownloadProgress {
    pub stage: String,
    pub done: u64,
    pub total: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct SimProgress {
    pub stage_idx: usize,
    pub stage_total: usize,
    pub stage_label: String,
    pub elapsed_secs: u64,
    pub log_tail: Vec<String>,
}

pub struct SimUiState {
    pub setup_expanded: Option<bool>,
    pub input_tab: InputTab,
    pub simc_text: String,
    pub parsed_cache: Option<Result<ParsedSimc, String>>,
    pub last_parsed_len: usize,
    pub last_parsed_hash: u64,
    pub sim_type: SimType,
    pub sim_type_user_chosen: bool,
    pub drop_track: DropTrack,
    pub drop_ilvl: u32,
    pub stages: Vec<Tag>,
    pub raidbots_url: String,
    pub download_progress: Option<DownloadProgress>,
    pub checking_simc: bool,
    pub sim_progress: Option<SimProgress>,
    pub importing_url: bool,
    pub importing_local: bool,
    pub setup_error: Option<InlineError>,
    pub local_error: Option<InlineError>,
    pub import_error: Option<InlineError>,
    pub show_log_details: bool,
}

impl Default for SimUiState {
    fn default() -> Self {
        Self {
            setup_expanded: None,
            input_tab: InputTab::LocalSim,
            simc_text: String::new(),
            parsed_cache: None,
            last_parsed_len: 0,
            last_parsed_hash: 0,
            sim_type: SimType::TopGear,
            sim_type_user_chosen: false,
            drop_track: DropTrack::Myth,
            drop_ilvl: DropTrack::Myth.default_ilvl(),
            stages: vec![Tag::T1, Tag::T5, Tag::Route],
            raidbots_url: String::new(),
            download_progress: None,
            checking_simc: false,
            sim_progress: None,
            importing_url: false,
            importing_local: false,
            setup_error: None,
            local_error: None,
            import_error: None,
            show_log_details: false,
        }
    }
}

impl SimUiState {
    pub fn refresh_parsed_simc(&mut self) {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.simc_text.hash(&mut h);
        let hash = h.finish();
        if self.last_parsed_len == self.simc_text.len()
            && self.last_parsed_hash == hash
            && (self.simc_text.is_empty() == self.parsed_cache.is_none())
        {
            return;
        }
        self.last_parsed_len = self.simc_text.len();
        self.last_parsed_hash = hash;
        if self.simc_text.trim().is_empty() {
            self.parsed_cache = None;
            return;
        }
        let parsed = sim_runner::parse_simc_text(&self.simc_text);
        if let Ok(ref p) = parsed
            && !self.sim_type_user_chosen
        {
            self.sim_type = if !p.bag_items.is_empty() {
                SimType::TopGear
            } else {
                SimType::QuickSim
            };
        }
        self.parsed_cache = Some(parsed);
    }
}

const ERR_CARD_BG: Color32 = Color32::from_rgb(0x2A, 0x18, 0x1D);

/// Inline non-blocking app auto-updater drawer rendered directly below `top_bar`.
/// Returns the rendered height in logical pixels (or `0.0` when nothing is drawn).
pub fn draw_update_drawer(app: &mut App, ui: &mut Ui) -> f32 {
    let phase = app.updater.phase.clone();
    match phase {
        UpdatePhase::Available(release) => {
            let resp = Frame::new()
                .fill(SURFACE2)
                .stroke(Stroke::new(1.0, BORDER_HI))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    // Row 1: Header + version transition chip + session snooze dismiss
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        ui.label(
                            RichText::new(updater::copy::version_available(release.version))
                                .font(semi(13.5))
                                .color(INK),
                        );
                        Frame::new()
                            .fill(WELL)
                            .stroke(Stroke::new(1.0, BORDER))
                            .corner_radius(CornerRadius::same(4))
                            .inner_margin(Margin::symmetric(7, 2))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    ui.label(
                                        RichText::new(format!("v{}", updater::current_app_version()))
                                            .font(mono(12.0))
                                            .color(INK2),
                                    );
                                    ui.label(RichText::new("→").font(mono(12.0)).color(MUTED));
                                    ui.label(
                                        RichText::new(&release.tag)
                                            .font(mono(12.0))
                                            .color(ORANGE_HI),
                                    );
                                });
                            });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let x_btn = egui::Button::new(
                                RichText::new("×").font(semi(15.0)).color(MUTED),
                            )
                            .fill(Color32::TRANSPARENT)
                            .stroke(Stroke::NONE);
                            if ui
                                .add(x_btn)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text("Remind me next launch")
                                .clicked()
                            {
                                app.updater.snooze_current();
                            }
                        });
                    });

                    ui.add_space(6.0);
                    // Row 2: 1-line summary + Release notes link + primary Download & Update CTA
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        if !release.summary.is_empty() {
                            ui.label(
                                RichText::new(&release.summary)
                                    .font(body(12.5))
                                    .color(INK2),
                            );
                        }
                        if info_link_btn(ui, updater::copy::LINK_RELEASE_NOTES).clicked() {
                            app.open_github_release(ui, Some(&release.release_notes_url));
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if primary_btn(ui, updater::copy::BTN_DOWNLOAD_UPDATE, true).clicked() {
                                app.start_update_download(release.clone(), ui.ctx());
                            }
                        });
                    });
                });
            paint_left_accent_rail(ui, resp.response.rect, ORANGE);
            resp.response.rect.height()
        }
        UpdatePhase::Downloading {
            downloaded_bytes,
            total_bytes,
            ..
        } => {
            let resp = Frame::new()
                .fill(SURFACE2)
                .stroke(Stroke::new(1.0, BORDER_HI))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let bytes_txt = match total_bytes {
                        Some(tot) if tot > 0 => format!(
                            "{:.1} / {:.1} MB",
                            downloaded_bytes as f64 / (1024.0 * 1024.0),
                            tot as f64 / (1024.0 * 1024.0),
                        ),
                        _ if downloaded_bytes > 0 => {
                            format!("{:.1} MB", downloaded_bytes as f64 / (1024.0 * 1024.0))
                        }
                        _ => String::new(),
                    };
                    let frac = total_bytes
                        .filter(|&t| t > 0)
                        .map(|t| (downloaded_bytes as f32 / t as f32).clamp(0.0, 1.0));
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        let bar_w = (ui.available_width() - 96.0).max(160.0);
                        ui.vertical(|ui| {
                            ui.set_width(bar_w);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                ui.label(
                                    RichText::new(updater::copy::STATUS_DOWNLOADING)
                                        .font(semi(13.0))
                                        .color(INK),
                                );
                                if !bytes_txt.is_empty() {
                                    ui.label(RichText::new(bytes_txt).font(mono(12.0)).color(INK2));
                                }
                            });
                            ui.add_space(5.0);
                            draw_progress_bar(ui, bar_w, 8.0, frac);
                        });
                        if cancel_btn(ui, updater::copy::BTN_CANCEL).clicked() {
                            app.cancel_update();
                        }
                    });
                });
            paint_left_accent_rail(ui, resp.response.rect, ORANGE);
            resp.response.rect.height()
        }
        UpdatePhase::Verifying { .. } => {
            let resp = Frame::new()
                .fill(SURFACE2)
                .stroke(Stroke::new(1.0, BORDER_HI))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        let bar_w = (ui.available_width() - 96.0).max(160.0);
                        ui.vertical(|ui| {
                            ui.set_width(bar_w);
                            ui.label(
                                RichText::new(updater::copy::STATUS_VERIFYING)
                                    .font(semi(13.0))
                                    .color(INK),
                            );
                            ui.add_space(5.0);
                            draw_progress_bar(ui, bar_w, 8.0, None);
                        });
                        if cancel_btn(ui, updater::copy::BTN_CANCEL).clicked() {
                            app.cancel_update();
                        }
                    });
                });
            paint_left_accent_rail(ui, resp.response.rect, ORANGE);
            resp.response.rect.height()
        }
        UpdatePhase::ReadyToApply {
            release,
            paused_for_sim,
            ..
        } => {
            let sim_running = app.is_sim_running();
            let resp = Frame::new()
                .fill(SURFACE2)
                .stroke(Stroke::new(1.0, WIN_BORDER))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        status_dot(ui, WIN);
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "Verified {} (SHA-256) — ready to apply.",
                                    release.tag
                                ))
                                .font(semi(13.0))
                                .color(WIN),
                            );
                            let note = if sim_running {
                                "A local simulation is running. Wait for it to finish, or click Restart & Apply now."
                            } else if paused_for_sim {
                                "Simulation finished. Click Restart & Apply to update and relaunch."
                            } else {
                                "Click Restart & Apply to finish installing this update."
                            };
                            ui.label(RichText::new(note).font(body(12.0)).color(INK2));
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            if secondary_btn(ui, updater::copy::BTN_LATER).clicked() {
                                app.updater.drawer_open = false;
                            }
                            if primary_btn(ui, updater::copy::BTN_RESTART_AND_APPLY, true).clicked()
                            {
                                app.apply_staged_update(ui.ctx());
                            }
                        });
                    });
                });
            paint_left_accent_rail(ui, resp.response.rect, WIN);
            resp.response.rect.height()
        }
        UpdatePhase::Applying { release } => {
            let resp = Frame::new()
                .fill(SURFACE2)
                .stroke(Stroke::new(1.0, WIN_BORDER))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        status_dot(ui, WIN);
                        ui.label(
                            RichText::new(updater::copy::updating_and_restarting(release.version))
                                .font(semi(13.0))
                                .color(WIN),
                        );
                    });
                });
            paint_left_accent_rail(ui, resp.response.rect, WIN);
            resp.response.rect.height()
        }
        UpdatePhase::MacFinderFallback {
            release,
            staged_app_path,
            permission_denied,
        } => {
            let (fill, border, rail_col) = if permission_denied {
                (ERR_CARD_BG, LOSS, LOSS)
            } else {
                (SURFACE2, WIN_BORDER, WIN)
            };
            let resp = Frame::new()
                .fill(fill)
                .stroke(Stroke::new(1.0, border))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        ui.vertical(|ui| {
                            let primary_msg = if permission_denied {
                                updater::copy::ERR_MACOS_PERMISSIONS.to_string()
                            } else {
                                updater::copy::macos_finder_fallback(release.version)
                            };
                            ui.label(
                                RichText::new(primary_msg)
                                    .font(semi(13.0))
                                    .color(if permission_denied { INK } else { WIN }),
                            );
                            ui.add_space(2.0);
                            ui.label(
                                RichText::new(updater::copy::MACOS_GATEKEEPER_REMINDER)
                                    .font(body(12.0))
                                    .color(INK2),
                            );
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let x_btn = egui::Button::new(
                                RichText::new("×").font(semi(15.0)).color(MUTED),
                            )
                            .fill(Color32::TRANSPARENT)
                            .stroke(Stroke::NONE);
                            if ui
                                .add(x_btn)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                app.updater.drawer_open = false;
                            }
                            if primary_btn(ui, updater::copy::BTN_SHOW_IN_FINDER, true).clicked() {
                                app.reveal_update_in_finder(ui, &staged_app_path);
                            }
                        });
                    });
                });
            paint_left_accent_rail(ui, resp.response.rect, rail_col);
            resp.response.rect.height()
        }
        UpdatePhase::Error {
            message,
            retry_release,
            retry_staged_dir,
            finder_fallback_path,
            ..
        } => {
            let resp = Frame::new()
                .fill(ERR_CARD_BG)
                .stroke(Stroke::new(1.0, LOSS))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        ui.label(RichText::new(&message).font(semi(13.0)).color(INK));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let x_btn = egui::Button::new(
                                RichText::new("×").font(semi(15.0)).color(MUTED),
                            )
                            .fill(Color32::TRANSPARENT)
                            .stroke(Stroke::NONE);
                            if ui
                                .add(x_btn)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                app.updater.dismiss_error();
                            }
                            if subtle_outline_btn(ui, updater::copy::BTN_OPEN_GITHUB_RELEASE)
                                .clicked()
                            {
                                let url = retry_release
                                    .as_ref()
                                    .map(|r| r.release_notes_url.as_str());
                                app.open_github_release(ui, url);
                            }
                            if let Some(ref finder_path) = finder_fallback_path
                                && primary_btn(ui, updater::copy::BTN_SHOW_IN_FINDER, true)
                                    .clicked()
                            {
                                app.reveal_update_in_finder(ui, finder_path);
                            }
                            if secondary_btn(ui, updater::copy::BTN_RETRY).clicked() {
                                if retry_release.is_some()
                                    && retry_staged_dir.as_ref().is_some_and(|d| d.is_dir())
                                {
                                    app.apply_staged_update(ui.ctx());
                                } else if let Some(rel) = retry_release.clone() {
                                    app.start_update_download(rel, ui.ctx());
                                } else {
                                    app.check_for_updates_manual(ui.ctx());
                                }
                            }
                        });
                    });
                });
            paint_left_accent_rail(ui, resp.response.rect, LOSS);
            resp.response.rect.height()
        }
        _ => 0.0,
    }
}

fn paint_left_accent_rail(ui: &Ui, r: egui::Rect, color: Color32) {
    ui.painter().rect_filled(
        egui::Rect::from_min_size(r.min, vec2(3.0, r.height())),
        CornerRadius::same(2),
        color,
    );
}

/// Slim non-blocking setup banner shown directly under `top_bar` on analysis tabs
/// when runs exist without SimulationCraft detected or Raidbots item data installed.
pub fn draw_setup_banner(app: &mut App, ui: &mut Ui) -> bool {
    let simc_missing = !app.simc_ready() && !app.sim_ui.checking_simc;
    let data_missing = !app.raidbots_files_ready();
    if app.chars.is_empty()
        || app.settings.setup_banner_dismissed
        || (!simc_missing && !data_missing)
    {
        return false;
    }
    let pending_candidate = app
        .pending_simc_candidate
        .clone()
        .filter(|p| p.is_file());
    let msg = match (simc_missing, pending_candidate.is_some(), data_missing) {
        (true, true, true) => "SimulationCraft was found locally (unverified) and Raidbots item data isn't installed yet.",
        (true, true, false) => "SimulationCraft was found locally — click Verify & Use to confirm.",
        (true, false, true) => "SimulationCraft wasn't found locally and Raidbots item data isn't installed yet.",
        (false, _, true) => "Raidbots item data isn't installed yet.",
        (true, false, false) => "SimulationCraft (simc) wasn't found locally.",
        (false, _, false) => return false,
    };
    let frame = Frame::new()
        .fill(ORANGE_BG)
        .stroke(Stroke::new(1.0, ORANGE))
        .corner_radius(CornerRadius::same(5))
        .inner_margin(Margin::symmetric(14, 8));
    let resp = frame.show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.label(RichText::new(msg).font(semi(13.5)).color(INK));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if secondary_btn(ui, "Dismiss").clicked() {
                    app.settings.setup_banner_dismissed = true;
                    app.save_settings();
                }
                if simc_missing {
                    if let Some(cand_path) = pending_candidate.clone() {
                        if primary_btn(ui, copy::BTN_VERIFY_SIMC, !app.sim_ui.checking_simc)
                            .clicked()
                        {
                            app.verify_simc_candidate(cand_path, ui.ctx());
                        }
                    }
                    if secondary_btn_enabled(ui, copy::BTN_RESCAN_SIMC, !app.sim_ui.checking_simc)
                        .clicked()
                    {
                        app.begin_simc_scan(ui.ctx(), true);
                    }
                    let get_resp = if data_missing || pending_candidate.is_some() {
                        secondary_btn(ui, copy::BTN_GET_SIMC)
                    } else {
                        primary_btn(ui, copy::BTN_GET_SIMC, true)
                    };
                    if get_resp.clicked() {
                        app.open_simc_download(ui);
                    }
                }
                if data_missing
                    && primary_btn(ui, copy::BTN_DOWNLOAD_RAIDBOTS_DATA, !app.is_downloading())
                        .clicked()
                {
                    app.tab = crate::app::Tab::Sim;
                    app.sim_ui.setup_expanded = Some(true);
                    app.begin_raidbots_download(ui.ctx());
                }
            });
        });
    });
    // 3px left ORANGE accent rail
    let r = resp.response.rect;
    ui.painter().rect_filled(
        egui::Rect::from_min_size(r.min, vec2(3.0, r.height())),
        CornerRadius::same(2),
        ORANGE,
    );
    true
}

/// Renders the `Sim & Import` tab inside `body`.
pub fn draw_sim_page(app: &mut App, ui: &mut Ui, body: egui::Rect) {
    app.sim_ui.refresh_parsed_simc();
    at(ui, body, |ui| {
        egui::ScrollArea::vertical()
            .id_salt("sim_import_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_width(body.width().max(320.0));
                ui.spacing_mut().item_spacing.y = 14.0;
                draw_engine_setup_card(app, ui);
                draw_workspace_card(app, ui);
            });
    });
}

fn draw_engine_setup_card(app: &mut App, ui: &mut Ui) {
    let simc_state = app.simc_component_state();
    let data_state = app.raidbots_component_state();
    let both_ready = matches!(simc_state, SimcState::Ready { .. })
        && matches!(data_state, DataState::Ready(_));
    let downloading = app.is_downloading();
    let checking = app.sim_ui.checking_simc;
    let expanded = app
        .sim_ui
        .setup_expanded
        .unwrap_or(!both_ready || downloading || checking || app.sim_ui.setup_error.is_some());

    let card_frame = Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(16, 14));

    card_frame.show(ui, |ui| {
        ui.set_width(ui.available_width());
        if !expanded && both_ready {
            // Auto-collapsed 1-row summary bar once both simc and Raidbots data are Ready.
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                status_dot(ui, WIN);
                ui.label(
                    RichText::new("SimulationCraft (simc)")
                        .font(semi(13.5))
                        .color(INK),
                );
                ui.label(
                    RichText::new(simc_state.pill_text())
                        .font(mono(12.0))
                        .color(WIN),
                );

                ui.label(RichText::new("·").color(MUTED));

                status_dot(ui, WIN);
                ui.label(
                    RichText::new("Raidbots Item Data")
                        .font(semi(13.5))
                        .color(INK),
                );
                let rb_meta = match &data_state {
                    DataState::Ready(Some(d)) => format!("{} ({d})", copy::STATUS_READY),
                    _ => copy::STATUS_READY.to_string(),
                };
                ui.label(RichText::new(rb_meta).font(mono(12.0)).color(WIN));

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if secondary_btn(ui, "Manage…").clicked() {
                        app.sim_ui.setup_expanded = Some(true);
                    }
                });
            });
        } else {
            // Expanded Engine & Data Setup Card
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(copy::SETUP_HEADLINE)
                        .font(display(18.0))
                        .color(INK),
                );
                if both_ready && !downloading && !checking {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if subtle_link_btn(ui, "Collapse").clicked() {
                            app.sim_ui.setup_expanded = Some(false);
                        }
                    });
                }
            });

            ui.add_space(2.0);
            ui.label(
                RichText::new(copy::SETUP_EXPLANATION)
                    .font(body(13.5))
                    .color(INK2),
            );
            ui.add_space(10.0);

            // Row 1: SimulationCraft (simc)
            draw_simc_setup_row(app, ui, &simc_state);
            ui.add_space(8.0);

            // Row 2: Raidbots Item Data
            draw_raidbots_setup_row(app, ui, &data_state);

            ui.add_space(8.0);
            ui.label(
                RichText::new(copy::ATTRIBUTION_NOTE)
                    .font(body(12.0))
                    .color(MUTED),
            );

            if let Some(err) = app.sim_ui.setup_error.clone() {
                ui.add_space(8.0);
                draw_inline_error(app, ui, &err, true);
            }
        }

        // Quiet manual app update check footer row (always accessible in Engine & Data Setup).
        draw_app_update_footer_row(app, ui);
    });
}

fn draw_app_update_footer_row(app: &mut App, ui: &mut Ui) {
    ui.add_space(10.0);
    let (sep_r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), egui::Sense::hover());
    ui.painter().line_segment(
        [sep_r.left_center(), sep_r.right_center()],
        Stroke::new(1.0, ROW_LINE),
    );
    ui.add_space(8.0);

    let phase = app.updater.phase.clone();
    let busy = app.updater.is_busy();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        ui.label(
            RichText::new(format!("App v{}", updater::current_app_version()))
                .font(mono(12.0))
                .color(MUTED),
        );
        match &phase {
            UpdatePhase::Checking { .. } => {
                ui.label(
                    RichText::new(updater::copy::STATUS_CHECKING)
                        .font(body(12.5))
                        .color(ORANGE),
                );
            }
            UpdatePhase::UpToDate { version } => {
                status_dot(ui, WIN);
                ui.label(
                    RichText::new(updater::copy::up_to_date(version))
                        .font(body(12.5))
                        .color(INK2),
                );
            }
            UpdatePhase::Available(r) => {
                status_dot(ui, ORANGE);
                ui.label(
                    RichText::new(updater::copy::version_available(r.version))
                        .font(semi(12.5))
                        .color(ORANGE_HI),
                );
            }
            UpdatePhase::Downloading { .. } => {
                ui.label(
                    RichText::new(updater::copy::STATUS_DOWNLOADING)
                        .font(body(12.5))
                        .color(ORANGE),
                );
            }
            UpdatePhase::Verifying { .. } => {
                ui.label(
                    RichText::new(updater::copy::STATUS_VERIFYING)
                        .font(body(12.5))
                        .color(ORANGE),
                );
            }
            UpdatePhase::ReadyToApply { release, .. } => {
                status_dot(ui, WIN);
                ui.label(
                    RichText::new(format!("Verified {} ready", release.tag))
                        .font(body(12.5))
                        .color(WIN),
                );
            }
            UpdatePhase::Applying { release } => {
                status_dot(ui, WIN);
                ui.label(
                    RichText::new(updater::copy::updating_and_restarting(release.version))
                        .font(body(12.5))
                        .color(WIN),
                );
            }
            UpdatePhase::MacFinderFallback { release, .. } => {
                status_dot(ui, WIN);
                ui.label(
                    RichText::new(updater::copy::macos_finder_fallback(release.version))
                        .font(body(12.0))
                        .color(INK2),
                );
            }
            UpdatePhase::Idle | UpdatePhase::Error { .. } => {}
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let btn_label = if matches!(phase, UpdatePhase::Checking { .. }) {
                updater::copy::STATUS_CHECKING
            } else {
                updater::copy::BTN_CHECK_FOR_UPDATES
            };
            if subtle_outline_btn_enabled(ui, btn_label, !busy).clicked() {
                app.check_for_updates_manual(ui.ctx());
            }
        });
    });
}

fn draw_simc_setup_row(app: &mut App, ui: &mut Ui, state: &SimcState) {
    let (dot_col, pill_col) = match state {
        SimcState::NotFound => (GOLD, GOLD),
        SimcState::Unverified { .. } => (GOLD, GOLD),
        SimcState::Checking => (ORANGE, ORANGE),
        SimcState::Ready { .. } => (WIN, WIN),
    };
    let checking = matches!(state, SimcState::Checking);
    let missing = matches!(state, SimcState::NotFound);
    let unverified_path = match state {
        SimcState::Unverified { path } => Some(path.clone()),
        _ => None,
    };

    Frame::new()
        .fill(WELL)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(5))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                status_dot(ui, dot_col);
                ui.label(
                    RichText::new("SimulationCraft (simc)")
                        .font(semi(13.5))
                        .color(INK),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    status_pill(ui, &state.pill_text(), pill_col);
                });
            });

            match state {
                SimcState::Ready {
                    path, is_custom, ..
                } => {
                    let prefix = if *is_custom {
                        "Verified"
                    } else {
                        "Auto-detected"
                    };
                    ui.add_space(3.0);
                    ui.label(
                        RichText::new(format!("{prefix} · {}", path.display()))
                            .font(mono(11.5))
                            .color(INK2),
                    );
                }
                SimcState::Unverified { path } => {
                    ui.add_space(3.0);
                    ui.label(
                        RichText::new(format!(
                            "Detected candidate · {} — click Verify & Use to confirm",
                            path.display()
                        ))
                        .font(mono(11.5))
                        .color(GOLD),
                    );
                }
                SimcState::NotFound => {
                    if let Some(custom) = &app.settings.custom_simc_path {
                        ui.add_space(3.0);
                        ui.label(
                            RichText::new(format!(
                                "Saved path not found: {}",
                                custom.display()
                            ))
                            .font(mono(11.5))
                            .color(GOLD),
                        );
                    }
                }
                SimcState::Checking => {}
            }

            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
                if let Some(cand_path) = unverified_path {
                    if primary_btn(ui, copy::BTN_VERIFY_SIMC, !checking).clicked() {
                        app.verify_simc_candidate(cand_path, ui.ctx());
                    }
                }
                let get_resp = if missing {
                    primary_btn(ui, copy::BTN_GET_SIMC, true)
                } else {
                    secondary_btn(ui, copy::BTN_GET_SIMC)
                };
                if get_resp.clicked() {
                    app.open_simc_download(ui);
                }

                if secondary_btn_enabled(ui, copy::BTN_RESCAN_SIMC, !checking).clicked() {
                    app.begin_simc_scan(ui.ctx(), true);
                }

                if subtle_outline_btn_enabled(ui, copy::BTN_BROWSE_SIMC, !checking).clicked() {
                    app.pick_existing_simc(ui);
                }

                if app.settings.custom_simc_path.is_some()
                    && subtle_link_btn(ui, copy::BTN_RESET_SIMC).clicked()
                {
                    app.reset_custom_simc(ui.ctx());
                }
            });
        });
}

fn draw_raidbots_setup_row(app: &mut App, ui: &mut Ui, state: &DataState) {
    let (dot_col, pill_col, date_meta) = match state {
        DataState::NotInstalled => (GOLD, GOLD, None),
        DataState::Downloading => (ORANGE, ORANGE, None),
        DataState::Ready(d) => (WIN, WIN, d.clone()),
    };

    Frame::new()
        .fill(WELL)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(5))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                status_dot(ui, dot_col);
                ui.label(
                    RichText::new("Raidbots Item Data")
                        .font(semi(13.5))
                        .color(INK),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    status_pill(ui, state.pill_text(), pill_col);
                });
            });

            ui.add_space(3.0);
            let sub = match date_meta {
                Some(d) => format!("rb_equippable-items.json, rb_instances.json · Updated {d}"),
                None => "rb_equippable-items.json, rb_instances.json".to_string(),
            };
            ui.label(
                RichText::new(sub)
                    .font(mono(11.5))
                    .color(if matches!(state, DataState::Ready(_)) {
                        INK2
                    } else {
                        MUTED
                    }),
            );

            ui.add_space(8.0);
            match state {
                DataState::Downloading => {
                    draw_download_progress_strip(app, ui);
                }
                DataState::NotInstalled => {
                    if primary_btn(ui, copy::BTN_DOWNLOAD_RAIDBOTS_DATA, true).clicked() {
                        app.begin_raidbots_download(ui.ctx());
                    }
                }
                DataState::Ready(_) => {
                    if secondary_btn(ui, copy::BTN_REFRESH_DATA).clicked() {
                        app.begin_raidbots_download(ui.ctx());
                    }
                }
            }
        });
}

fn draw_download_progress_strip(app: &mut App, ui: &mut Ui) {
    let prog = app.sim_ui.download_progress.clone();
    let (label, frac) = match prog {
        Some(p) => {
            let bytes_str = match p.total {
                Some(tot) if tot > 0 => format!(
                    "{} {:.1} MB / {:.1} MB",
                    p.stage,
                    p.done as f64 / (1024.0 * 1024.0),
                    tot as f64 / (1024.0 * 1024.0)
                ),
                _ if p.done > 0 => {
                    format!("{} {:.1} MB", p.stage, p.done as f64 / (1024.0 * 1024.0))
                }
                _ => p.stage,
            };
            let f = p
                .total
                .filter(|&t| t > 0)
                .map(|t| (p.done as f32 / t as f32).clamp(0.0, 1.0));
            (bytes_str, f)
        }
        None => (copy::STATUS_DOWNLOADING.to_string(), None),
    };

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        let bar_w = (ui.available_width() - 96.0).max(160.0);
        ui.vertical(|ui| {
            ui.set_width(bar_w);
            ui.label(RichText::new(label).font(mono(12.0)).color(INK));
            ui.add_space(4.0);
            draw_progress_bar(ui, bar_w, 8.0, frac);
        });
        if cancel_btn(ui, copy::BTN_CANCEL).clicked() {
            app.cancel_download();
        }
    });
}

fn draw_workspace_card(app: &mut App, ui: &mut Ui) {
    Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(16, 14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());

            // Segmented mode switch in WELL container
            Frame::new()
                .fill(WELL)
                .stroke(Stroke::new(1.0, BORDER))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::same(3))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let half = ((ui.available_width() - 4.0) / 2.0).max(120.0);
                        let tabs = [
                            (InputTab::LocalSim, copy::TAB_LOCAL_SIM),
                            (InputTab::ImportRaidbots, copy::TAB_IMPORT_RAIDBOTS),
                        ];
                        for (t, lbl) in tabs {
                            let active = app.sim_ui.input_tab == t;
                            let btn = egui::Button::new(
                                RichText::new(lbl)
                                    .font(semi(13.5))
                                    .color(if active { BG } else { INK2 }),
                            )
                            .fill(if active { ORANGE } else { Color32::TRANSPARENT })
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(4))
                            .min_size(vec2(half, 30.0));
                            if ui
                                .add(btn)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                app.sim_ui.input_tab = t;
                            }
                        }
                    });
                });

            ui.add_space(14.0);

            match app.sim_ui.input_tab {
                InputTab::LocalSim => draw_local_sim_tab(app, ui),
                InputTab::ImportRaidbots => draw_import_raidbots_tab(app, ui),
            }
        });
}

fn draw_local_sim_tab(app: &mut App, ui: &mut Ui) {
    // 1. Input Header Row
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("Paste /simc output from the SimulationCraft WoW addon")
                .font(semi(13.5))
                .color(INK),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if !app.sim_ui.simc_text.is_empty()
                && subtle_link_btn(ui, "Clear").clicked()
            {
                app.sim_ui.simc_text.clear();
                app.sim_ui.parsed_cache = None;
                app.sim_ui.local_error = None;
            }
            if secondary_btn(ui, copy::BTN_PASTE_CLIPBOARD).clicked() {
                match read_system_clipboard() {
                    Ok(text) if !text.trim().is_empty() => {
                        app.sim_ui.simc_text = text;
                        app.sim_ui.local_error = None;
                        app.sim_ui.refresh_parsed_simc();
                    }
                    Ok(_) => {
                        app.toast(ui, "Clipboard is empty".into());
                    }
                    Err(e) => {
                        app.toast(ui, format!("Could not read clipboard: {e}"));
                    }
                }
            }
        });
    });

    ui.add_space(6.0);

    // 2. Multiline /simc Input Box
    Frame::new()
        .fill(WELL)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(5))
        .inner_margin(Margin::same(8))
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("simc_input_scroll")
                .max_height(180.0)
                .show(ui, |ui| {
                    let edit = egui::TextEdit::multiline(&mut app.sim_ui.simc_text)
                        .font(mono(12.5))
                        .text_color(INK)
                        .hint_text(
                            RichText::new(copy::SIMC_PLACEHOLDER)
                                .font(mono(12.5))
                                .color(MUTED),
                        )
                        .frame(Frame::NONE)
                        .desired_rows(7)
                        .desired_width(f32::INFINITY);
                    if ui.add(edit).changed() {
                        app.sim_ui.local_error = None;
                        app.sim_ui.refresh_parsed_simc();
                    }
                });
        });

    ui.add_space(8.0);

    // 3. Live Parsed Character Summary Pill
    match &app.sim_ui.parsed_cache {
        Some(Ok(parsed)) => {
            let full_spec = parsed.full_spec_display();
            let col = spec_color(&full_spec);
            Frame::new()
                .fill(SURFACE2)
                .stroke(Stroke::new(1.0, WIN_BORDER))
                .corner_radius(CornerRadius::same(5))
                .inner_margin(Margin::symmetric(10, 5))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        status_dot(ui, col);
                        ui.label(
                            RichText::new(format!("{} · {}", parsed.character_name, full_spec))
                                .font(semi(13.0))
                                .color(col),
                        );
                        let ilvl_part = parsed
                            .avg_ilvl
                            .map(|l| format!("· ilvl {l}"))
                            .unwrap_or_default();
                        let bag_n = parsed.bag_items.len();
                        let meta = format!(
                            "{ilvl_part} · {bag_n} bag item{} detected",
                            if bag_n == 1 { "" } else { "s" }
                        );
                        ui.label(RichText::new(meta.trim()).font(mono(12.0)).color(INK2));
                    });
                });
        }
        Some(Err(msg)) => {
            Frame::new()
                .fill(ORANGE_BG)
                .stroke(Stroke::new(1.0, GOLD))
                .corner_radius(CornerRadius::same(5))
                .inner_margin(Margin::symmetric(10, 5))
                .show(ui, |ui| {
                    ui.label(RichText::new(msg).font(body(12.5)).color(GOLD));
                });
        }
        None => {}
    }

    ui.add_space(12.0);

    // 4. Compact Sim Profile Controls (2 clean rows)
    // Row A — Sim Type
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
        ui.label(RichText::new("SIM TYPE").font(semi(11.5)).color(MUTED));
        for st in SimType::ALL {
            let on = app.sim_ui.sim_type == st;
            let btn = egui::Button::new(
                RichText::new(st.label())
                    .font(semi(12.5))
                    .color(if on { BG } else { INK2 }),
            )
            .fill(if on { ORANGE } else { WELL })
            .stroke(Stroke::new(1.0, if on { ORANGE } else { BORDER }))
            .corner_radius(CornerRadius::same(4));
            if ui
                .add(btn)
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                app.sim_ui.sim_type = st;
                app.sim_ui.sim_type_user_chosen = true;
            }
        }
        if app.sim_ui.sim_type == SimType::Droptimizer && !app.raidbots_files_ready() {
            ui.label(
                RichText::new("Requires Raidbots item data")
                    .font(body(12.0))
                    .color(GOLD),
            );
        }
    });

    if app.sim_ui.sim_type == SimType::Droptimizer {
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
            ui.label(RichText::new("DROP TRACK").font(semi(11.5)).color(MUTED));
            for track in DropTrack::PRESETS {
                let on = app.sim_ui.drop_track == track;
                let lbl = format!("{} ({})", track.label(), track.default_ilvl());
                let btn = egui::Button::new(
                    RichText::new(lbl)
                        .font(semi(12.0))
                        .color(if on { INK } else { INK2 }),
                )
                .fill(if on { ORANGE_BG } else { WELL })
                .stroke(Stroke::new(1.0, if on { ORANGE } else { BORDER }))
                .corner_radius(CornerRadius::same(4));
                if ui
                    .add(btn)
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    app.sim_ui.drop_track = track;
                    app.sim_ui.drop_ilvl = track.default_ilvl();
                }
            }
            ui.add_space(6.0);
            ui.label(RichText::new("ilvl").font(body(12.0)).color(INK2));
            let dv = egui::DragValue::new(&mut app.sim_ui.drop_ilvl)
                .range(200..=500)
                .speed(0.5);
            if ui.add(dv).changed() {
                app.sim_ui.drop_track = DropTrack::from_ilvl(app.sim_ui.drop_ilvl);
            }
        });
    }

    ui.add_space(8.0);

    // Row B — Fight Stages + Presets
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
        ui.label(RichText::new("STAGES").font(semi(11.5)).color(MUTED));

        let presets: [(&str, &[Tag]); 3] = [
            ("M+ + Raid (Default)", &[Tag::T1, Tag::T5, Tag::Route]),
            ("Raid Only", &[Tag::T1]),
            ("Dungeon Slice", &[Tag::T1, Tag::Slice]),
        ];
        for (lbl, tags) in presets {
            let matches_preset = app.sim_ui.stages.len() == tags.len()
                && tags.iter().all(|t| app.sim_ui.stages.contains(t));
            let btn = egui::Button::new(
                RichText::new(lbl)
                    .font(body(12.0))
                    .color(if matches_preset { INK } else { INK2 }),
            )
            .fill(if matches_preset { SURFACE2 } else { Color32::TRANSPARENT })
            .stroke(Stroke::new(
                1.0,
                if matches_preset { BORDER_HI } else { BORDER },
            ))
            .corner_radius(CornerRadius::same(4));
            if ui
                .add(btn)
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                app.sim_ui.stages = tags.to_vec();
            }
        }
    });

    ui.add_space(6.0);

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
        let stage_defs = [
            (Tag::T1, "1 Target (1t)"),
            (Tag::T5, "5 Target (5t)"),
            (Tag::Route, "M+ Route (rt)"),
            (Tag::Slice, "Dungeon Slice (ds)"),
            (Tag::T8, "8 Target (8t)"),
        ];
        for (tag, label) in stage_defs {
            let on = app.sim_ui.stages.contains(&tag);
            let btn = egui::Button::new(
                RichText::new(label)
                    .font(semi(12.5))
                    .color(if on { INK } else { MUTED }),
            )
            .fill(if on { ORANGE_BG } else { WELL })
            .stroke(Stroke::new(1.0, if on { ORANGE } else { BORDER }))
            .corner_radius(CornerRadius::same(4));
            if ui
                .add(btn)
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                if on {
                    if app.sim_ui.stages.len() > 1 {
                        app.sim_ui.stages.retain(|t| *t != tag);
                    }
                } else {
                    app.sim_ui.stages.push(tag);
                }
            }
        }
    });

    ui.add_space(14.0);

    // 5. Run Action & Live Progress Strip
    if app.is_sim_running() {
        draw_sim_progress_strip(app, ui);
    } else {
        let simc_ok = app.simc_ready();
        let has_valid_paste = matches!(app.sim_ui.parsed_cache, Some(Ok(_)));
        let applying_update = app.updater.is_applying();
        let can_click = !applying_update && !app.sim_ui.simc_text.trim().is_empty();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            let btn = egui::Button::new(
                RichText::new(copy::BTN_RUN_LOCAL_SIM)
                    .font(semi(14.0))
                    .color(if can_click && simc_ok && has_valid_paste {
                        BG
                    } else {
                        MUTED
                    }),
            )
            .fill(if can_click && simc_ok && has_valid_paste {
                ORANGE
            } else {
                SURFACE2
            })
            .stroke(Stroke::NONE)
            .corner_radius(CornerRadius::same(5))
            .min_size(vec2(150.0, 34.0));
            let resp = ui.add_enabled(!applying_update, btn);
            let resp = if !applying_update {
                resp.on_hover_cursor(egui::CursorIcon::PointingHand)
            } else {
                resp
            };
            let resp = if applying_update {
                resp.on_disabled_hover_text("Applying app update…")
            } else if !simc_ok {
                resp.on_hover_text(copy::ERR_MISSING_SIMC)
            } else if app.sim_ui.simc_text.trim().is_empty() {
                resp.on_hover_text(copy::SIMC_PLACEHOLDER)
            } else {
                resp
            };
            if resp.clicked() {
                app.try_start_local_sim(ui.ctx());
            }

            let stage_n = app.sim_ui.stages.len();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(format!(
                        "Runs locally on your CPU · {stage_n} stage{} selected",
                        if stage_n == 1 { "" } else { "s" }
                    ))
                    .font(body(12.5))
                    .color(MUTED),
                );
            });
        });
    }

    if let Some(err) = app.sim_ui.local_error.clone() {
        ui.add_space(10.0);
        draw_inline_error(app, ui, &err, false);
    }
}

fn draw_sim_progress_strip(app: &mut App, ui: &mut Ui) {
    let prog = app.sim_ui.sim_progress.clone();
    let (status_line, frac, log_tail) = match prog {
        Some(p) => {
            let mins = p.elapsed_secs / 60;
            let secs = p.elapsed_secs % 60;
            let line = format!(
                "Stage {} of {} · {} · {:02}:{:02}",
                p.stage_idx, p.stage_total, p.stage_label, mins, secs
            );
            let frac = if p.stage_total > 0 {
                Some(((p.stage_idx.saturating_sub(1)) as f32 + 0.35) / p.stage_total as f32)
            } else {
                None
            };
            (line, frac, p.log_tail)
        }
        None => ("Starting SimulationCraft…".to_string(), None, Vec::new()),
    };

    Frame::new()
        .fill(WELL)
        .stroke(Stroke::new(1.0, BORDER_HI))
        .corner_radius(CornerRadius::same(5))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                let bar_w = (ui.available_width() - 96.0).max(160.0);
                ui.vertical(|ui| {
                    ui.set_width(bar_w);
                    ui.label(RichText::new(status_line).font(mono(12.5)).color(INK));
                    ui.add_space(5.0);
                    draw_progress_bar(ui, bar_w, 8.0, frac);
                });
                if cancel_btn(ui, copy::BTN_CANCEL).clicked() {
                    app.cancel_local_sim();
                }
            });
            if !log_tail.is_empty() {
                ui.add_space(6.0);
                let toggle_lbl = if app.sim_ui.show_log_details {
                    "Hide live log"
                } else {
                    "Show live log"
                };
                if subtle_link_btn(ui, toggle_lbl).clicked() {
                    app.sim_ui.show_log_details = !app.sim_ui.show_log_details;
                }
                if app.sim_ui.show_log_details {
                    egui::ScrollArea::vertical()
                        .id_salt("sim_log_tail")
                        .max_height(110.0)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(log_tail.join("\n"))
                                    .font(mono(11.0))
                                    .color(INK2),
                            );
                        });
                }
            }
        });
}

fn draw_import_raidbots_tab(app: &mut App, ui: &mut Ui) {
    ui.label(
        RichText::new("Raidbots report URL")
            .font(semi(13.5))
            .color(INK),
    );
    ui.add_space(6.0);

    let fetching = app.sim_ui.importing_url;
    let importing_busy = app.sim_ui.importing_url || app.sim_ui.importing_local;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let btn_w = 148.0;
        let input_w = (ui.available_width() - btn_w - 8.0).max(200.0);
        Frame::new()
            .fill(WELL)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(CornerRadius::same(5))
            .inner_margin(Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.set_width((input_w - 20.0).max(160.0));
                let edit = egui::TextEdit::singleline(&mut app.sim_ui.raidbots_url)
                    .font(mono(13.0))
                    .text_color(INK)
                    .hint_text(
                        RichText::new(copy::RAIDBOTS_URL_PLACEHOLDER)
                            .font(mono(13.0))
                            .color(MUTED),
                    )
                    .frame(Frame::NONE)
                    .desired_width(f32::INFINITY);
                let r = ui.add_enabled(!fetching, edit);
                if r.changed() {
                    app.sim_ui.import_error = None;
                }
                if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) && !fetching {
                    app.try_start_raidbots_import(ui.ctx());
                }
            });

        let lbl = if fetching {
            "Fetching data.json…"
        } else {
            copy::BTN_IMPORT_REPORT
        };
        let btn = egui::Button::new(
            RichText::new(lbl)
                .font(semi(13.5))
                .color(if !fetching { BG } else { INK2 }),
        )
        .fill(if !fetching { ORANGE } else { SURFACE2 })
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(5))
        .min_size(vec2(btn_w, 32.0));
        if ui
            .add_enabled(!fetching, btn)
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .clicked()
        {
            app.try_start_raidbots_import(ui.ctx());
        }
    });

    ui.add_space(6.0);
    ui.label(
        RichText::new("Fetches the public report data.json directly and ranks upgrades, farm targets, and noise thresholds locally.")
            .font(body(12.0))
            .color(MUTED),
    );

    ui.add_space(12.0);
    let (sep_r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), egui::Sense::hover());
    ui.painter()
        .line_segment([sep_r.left_center(), sep_r.right_center()], Stroke::new(1.0, ROW_LINE));
    ui.add_space(12.0);

    // Local File & Convenience Row
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        let local_lbl = if app.sim_ui.importing_local {
            "Importing JSON…"
        } else {
            copy::BTN_OPEN_LOCAL_JSON
        };
        if secondary_btn_enabled(ui, local_lbl, !importing_busy).clicked() {
            app.pick_and_import_local_json(ui);
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            if info_link_btn(ui, "Open Raidbots ↗").clicked() {
                if let Err(e) = raidbots_import::open_raidbots_in_browser() {
                    app.toast(ui, format!("Could not open browser: {e}"));
                }
            }
            if info_link_btn(ui, "Copy /simc").clicked() {
                ui.ctx().copy_text("/simc".into());
                app.toast(ui, "Copied /simc to clipboard".into());
            }
        });
    });

    if let Some(err) = app.sim_ui.import_error.clone() {
        ui.add_space(10.0);
        draw_inline_error(app, ui, &err, false);
    }
}

fn draw_inline_error(app: &mut App, ui: &mut Ui, err: &InlineError, is_setup: bool) {
    Frame::new()
        .fill(ERR_CARD_BG)
        .stroke(Stroke::new(1.0, LOSS))
        .corner_radius(CornerRadius::same(5))
        .inner_margin(Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(&err.message).font(semi(13.0)).color(INK));
            if let Some(details) = &err.details
                && err.kind == ErrorKind::SimProcess
            {
                ui.add_space(4.0);
                egui::ScrollArea::vertical()
                    .id_salt("err_details_scroll")
                    .max_height(100.0)
                    .show(ui, |ui| {
                        ui.label(RichText::new(details).font(mono(11.0)).color(INK2));
                    });
            }
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 4.0);
                match err.kind {
                    ErrorKind::Download => {
                        if secondary_btn_enabled(ui, "Retry", !app.is_downloading()).clicked() {
                            app.begin_raidbots_download(ui.ctx());
                        }
                    }
                    ErrorKind::MissingSimc => {
                        if let Some(cand_path) = app
                            .pending_simc_candidate
                            .clone()
                            .filter(|p| p.is_file())
                        {
                            if primary_btn(ui, copy::BTN_VERIFY_SIMC, !app.sim_ui.checking_simc)
                                .clicked()
                            {
                                app.verify_simc_candidate(cand_path, ui.ctx());
                            }
                            if secondary_btn(ui, copy::BTN_GET_SIMC).clicked() {
                                app.open_simc_download(ui);
                            }
                        } else if primary_btn(ui, copy::BTN_GET_SIMC, true).clicked() {
                            app.open_simc_download(ui);
                        }
                        if secondary_btn_enabled(
                            ui,
                            copy::BTN_RESCAN_SIMC,
                            !app.sim_ui.checking_simc,
                        )
                        .clicked()
                        {
                            app.begin_simc_scan(ui.ctx(), true);
                        }
                        if subtle_outline_btn_enabled(
                            ui,
                            copy::BTN_BROWSE_SIMC,
                            !app.sim_ui.checking_simc,
                        )
                        .clicked()
                        {
                            app.pick_existing_simc(ui);
                        }
                    }
                    ErrorKind::SimProcess => {
                        if secondary_btn(ui, "Retry").clicked() {
                            app.try_start_local_sim(ui.ctx());
                        }
                    }
                    ErrorKind::RaidbotsFetch => {
                        if secondary_btn(ui, "Retry").clicked() {
                            app.try_start_raidbots_import(ui.ctx());
                        }
                        if subtle_outline_btn(ui, copy::BTN_OPEN_LOCAL_JSON).clicked() {
                            app.pick_and_import_local_json(ui);
                        }
                    }
                    ErrorKind::LocalJson => {
                        if secondary_btn(ui, copy::BTN_OPEN_LOCAL_JSON).clicked() {
                            app.pick_and_import_local_json(ui);
                        }
                    }
                }
                if let Some(details) = &err.details
                    && !details.is_empty()
                    && subtle_outline_btn(ui, "Copy error details").clicked()
                {
                    ui.ctx().copy_text(details.clone());
                    app.toast(ui, "Copied error details".into());
                }
                if is_setup && subtle_link_btn(ui, "Dismiss").clicked() {
                    app.sim_ui.setup_error = None;
                }
            });
        });
}

fn status_dot(ui: &mut Ui, color: Color32) {
    let (r, _) = ui.allocate_exact_size(vec2(8.0, 8.0), egui::Sense::hover());
    ui.painter().circle_filled(r.center(), 4.0, color);
}

fn status_pill(ui: &mut Ui, text: &str, color: Color32) {
    Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, color.gamma_multiply(0.55)))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(7, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(text).font(monob(11.0)).color(color));
        });
}

fn draw_progress_bar(ui: &mut Ui, width: f32, height: f32, fraction: Option<f32>) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), egui::Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, 3.0, WELL);
    p.rect_stroke(
        rect,
        3.0,
        Stroke::new(1.0, BORDER),
        egui::StrokeKind::Inside,
    );
    match fraction {
        Some(f) => {
            let w = (rect.width() * f.clamp(0.02, 1.0)).max(6.0);
            p.rect_filled(
                egui::Rect::from_min_size(rect.min, vec2(w, rect.height())),
                3.0,
                ORANGE,
            );
        }
        None => {
            let t = ui.input(|i| i.time) as f32;
            let bar_w = rect.width() * 0.28;
            let phase = ((t * 0.7) % 1.0) * (rect.width() + bar_w) - bar_w;
            let x0 = (rect.left() + phase).max(rect.left());
            let x1 = (rect.left() + phase + bar_w).min(rect.right());
            if x1 > x0 {
                p.rect_filled(
                    egui::Rect::from_min_max(
                        egui::pos2(x0, rect.top()),
                        egui::pos2(x1, rect.bottom()),
                    ),
                    3.0,
                    ORANGE,
                );
            }
            ui.ctx().request_repaint();
        }
    }
}

fn primary_btn(ui: &mut Ui, text: &str, enabled: bool) -> egui::Response {
    let btn = egui::Button::new(
        RichText::new(text)
            .font(semi(13.0))
            .color(if enabled { BG } else { MUTED }),
    )
    .fill(if enabled { ORANGE } else { SURFACE2 })
    .stroke(Stroke::NONE)
    .corner_radius(CornerRadius::same(4))
    .min_size(vec2(0.0, 28.0));
    ui.add_enabled(enabled, btn)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn secondary_btn(ui: &mut Ui, text: &str) -> egui::Response {
    secondary_btn_enabled(ui, text, true)
}

fn secondary_btn_enabled(ui: &mut Ui, text: &str, enabled: bool) -> egui::Response {
    let btn = egui::Button::new(
        RichText::new(text)
            .font(semi(12.5))
            .color(if enabled { INK } else { MUTED }),
    )
    .fill(SURFACE2)
    .stroke(Stroke::new(1.0, BORDER_HI))
    .corner_radius(CornerRadius::same(4))
    .min_size(vec2(0.0, 28.0));
    ui.add_enabled(enabled, btn)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn subtle_outline_btn(ui: &mut Ui, text: &str) -> egui::Response {
    subtle_outline_btn_enabled(ui, text, true)
}

fn subtle_outline_btn_enabled(ui: &mut Ui, text: &str, enabled: bool) -> egui::Response {
    let btn = egui::Button::new(
        RichText::new(text)
            .font(body(12.5))
            .color(if enabled { INK2 } else { MUTED }),
    )
    .fill(SURFACE)
    .stroke(Stroke::new(1.0, BORDER))
    .corner_radius(CornerRadius::same(4))
    .min_size(vec2(0.0, 28.0));
    ui.add_enabled(enabled, btn)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn cancel_btn(ui: &mut Ui, text: &str) -> egui::Response {
    let btn = egui::Button::new(RichText::new(text).font(semi(12.5)).color(LOSS))
        .fill(SURFACE2)
        .stroke(Stroke::new(1.0, BORDER_HI))
        .corner_radius(CornerRadius::same(4))
        .min_size(vec2(76.0, 28.0));
    ui.add(btn).on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn subtle_link_btn(ui: &mut Ui, text: &str) -> egui::Response {
    let btn = egui::Button::new(RichText::new(text).font(body(12.5)).color(MUTED))
        .fill(Color32::TRANSPARENT)
        .stroke(Stroke::NONE);
    ui.add(btn).on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn info_link_btn(ui: &mut Ui, text: &str) -> egui::Response {
    let btn = egui::Button::new(RichText::new(text).font(semi(12.5)).color(INFO))
        .fill(Color32::TRANSPARENT)
        .stroke(Stroke::NONE);
    ui.add(btn).on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn read_system_clipboard() -> Result<String, String> {
    let mut cb = arboard::Clipboard::new().map_err(|e| e.to_string())?;
    cb.get_text().map_err(|e| e.to_string())
}
