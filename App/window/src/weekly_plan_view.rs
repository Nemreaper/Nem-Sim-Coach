//! Weekly Plan tab UI (`Ctrl+7`, `--tab weeklyplan`):
//! - State 1: No `/simc` profile loaded -> directs user to `Sim & Import` (`Ctrl+6`).
//! - State 2: No Great Vault choices -> manual paste textarea + `Parse Vault`.
//! - State 3: Uncached Raidbots pool -> `Top Gain` fallback + `Download Raidbots Data` (`data_job`).
//! - State 4: Running `sim_job` or `install_in_progress` -> disabled sim triggers + live progress.
//! - State 5: Missing upgrade-track bonuses (`!has_bonuses`) or store warning -> amber banner
//!   with `Download Raidbots Data` (`data_job`).
//! - State 6: Full 3-section plan (Great Vault Winner / Take Tokens / Skipped Choices; M+ Dungeon
//!   EV/run + Any-Upgrade % + Loot-Spec Selector + `"not simmed"` banner; Mistcrest `+1` Rank
//!   allocator with `/simc` prefill, editable override, `Reset to /simc`, and flat-20 note).
//!
//! Zero direct filesystem I/O: all catalog, bonuses, run metadata, and saved results come from
//! `model.rs` off the UI thread.
use crate::app::App;
use crate::app_state::Tab;
use crate::engine_mgr::copy;
use crate::sim_view::InlineError;
use crate::theme::*;
use eframe::egui::{self, Frame, Margin, Rect, Stroke, Ui, vec2};
use engine::simc_profile::{ParsedSimc, parse_vault_text};
use engine::weekly_plan::{
    CURRENCY_ADVENTURER_MISTCREST, CURRENCY_CHAMPION_MISTCREST, CURRENCY_HERO_MISTCREST,
    CURRENCY_MYTH_MISTCREST, CURRENCY_VETERAN_MISTCREST, CrestAllocationStatus, GainNoiseStatus,
    MISTCREST_DEFS, MplusPlanResult, MplusRankingMode, VaultVerdict, WeeklyPlanSimKind,
    allocate_crest_upgrades, crest_input_fingerprint, evaluate_vault_result, mistcrest_name,
    rank_mplus_dungeons, result_matches_fingerprint, select_latest_droptimizer_index,
    vault_input_fingerprint,
};
use engine::wow::{WOW_SPECS, slot_label};

/// Commits the ephemeral manual Vault draft for `char_key` into `weekly_plan_store` and persists
/// `weekly_plan.json` ONLY when valid Vault items are parsed (`F4`). Returns parsed item count.
pub(crate) fn commit_manual_vault_draft(app: &mut App, char_key: &str) -> usize {
    let draft = app
        .manual_vault_draft
        .get(char_key)
        .cloned()
        .unwrap_or_default();
    let parsed_count = parse_vault_text(&draft).len();
    if parsed_count > 0 {
        app.weekly_plan_store
            .characters
            .entry(char_key.to_string())
            .or_default()
            .manual_vault_text = draft;
        app.save_weekly_plan_store();
    }
    parsed_count
}

/// Renders the full Weekly Plan page inside `body`. Reachable even when `chars.is_empty()`.
pub fn draw_weekly_plan_page(app: &mut App, ui: &mut Ui, body: Rect) {
    app.sim_ui.refresh_parsed_simc();

    let scroll_id = ui.scope_id().with("weekly-plan-scroll");
    egui::ScrollArea::vertical()
        .id_salt(scroll_id)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_min_width((body.width() - 12.0).max(320.0));
            ui.spacing_mut().item_spacing = vec2(8.0, 10.0);

            // State 5a: Missing upgrade-track bonuses (`rb_bonuses.json`) amber banner with data_job action.
            if !app.has_bonuses {
                let dl_ctx = ui.ctx().clone();
                draw_amber_banner(
                    ui,
                    "Upgrade-track data (rb_bonuses.json) is not downloaded yet",
                    "Crest Upgrade (+1 rank) sims require Raidbots bonuses.json. Download Raidbots Data to fetch instances, items, and upgrade tracks together.",
                    Some((
                        if app.is_downloading() {
                            copy::STATUS_DOWNLOADING
                        } else {
                            copy::BTN_DOWNLOAD_RAIDBOTS_DATA
                        },
                        !app.is_downloading() && !app.install_in_progress && app.root.is_some(),
                    )),
                    || app.begin_raidbots_download(&dl_ctx),
                );
            }

            // State 5b: Corrupt / unknown-version weekly_plan.json recovery banner.
            if let Some(warn) = app.weekly_plan_store_warning.clone() {
                let mut dismiss = false;
                draw_amber_banner(
                    ui,
                    "Weekly Plan settings were reset",
                    &warn,
                    Some(("Dismiss", true)),
                    || dismiss = true,
                );
                if dismiss {
                    app.weekly_plan_store_warning = None;
                }
            }

            // State 4: Running sim_job or update install latch notice.
            let sim_busy = app.is_sim_running();
            let controls_locked = sim_busy || app.install_in_progress;
            if app.install_in_progress {
                draw_info_banner(
                    ui,
                    "Update installation in progress",
                    "Simulation triggers are temporarily disabled until the update completes.",
                    None,
                    || {},
                );
            } else if sim_busy {
                let detail = if let Some(ref prog) = app.sim_ui.sim_progress {
                    format!(
                        "Stage {}/{}: {} ({}s elapsed)",
                        prog.stage_idx, prog.stage_total, prog.stage_label, prog.elapsed_secs
                    )
                } else {
                    "Simulation running in background…".to_string()
                };
                draw_info_banner(
                    ui,
                    "Simulation in progress",
                    &detail,
                    Some((copy::BTN_CANCEL, true)),
                    || app.cancel_local_sim(),
                );
            }

            // Surface Weekly Plan, setup/download, and local-sim errors prominently (`F5`).
            if let Some(err) = app.weekly_plan_error.clone()
                && draw_inline_error_card(ui, &err)
            {
                app.weekly_plan_error = None;
            }
            if let Some(err) = app.sim_ui.setup_error.clone()
                && draw_inline_error_card(ui, &err)
            {
                app.sim_ui.setup_error = None;
            }
            if let Some(err) = app.sim_ui.local_error.clone()
                && draw_inline_error_card(ui, &err)
            {
                app.sim_ui.local_error = None;
            }

            // State 1: No valid `/simc` profile loaded yet.
            let parsed_opt = match &app.sim_ui.parsed_cache {
                Some(Ok(p)) => Some(p.clone()),
                _ => None,
            };
            let Some(parsed) = parsed_opt else {
                draw_no_profile_state(app, ui);
                return;
            };

            let Some(char_key) = app.weekly_plan_char_key() else {
                draw_no_profile_state(app, ui);
                return;
            };

            // Character & Loot-Spec Header Strip
            draw_header_card(app, ui, &parsed, &char_key);

            // Section 1: Great Vault Decision (State 2 & State 6)
            draw_vault_section(app, ui, &parsed, &char_key, controls_locked);

            // Section 2: Mythic+ Dungeon Expected Value (State 3 & State 6)
            draw_mplus_section(app, ui, &parsed, &char_key, controls_locked);

            // Section 3: Mistcrest Upgrade Allocator (+1 Rank) (State 6)
            draw_crest_section(app, ui, &parsed, &char_key, controls_locked);
        });
}

fn section_frame() -> Frame {
    Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(6.0)
        .inner_margin(Margin::same(14))
}

/// Renders an inline red error card and returns `true` if the user clicked `Dismiss`.
fn draw_inline_error_card(ui: &mut Ui, err: &InlineError) -> bool {
    let mut dismissed = false;
    Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, LOSS))
        .corner_radius(6.0)
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.label(
                    egui::RichText::new(&err.message)
                        .font(semi(13.5))
                        .color(LOSS),
                );
                if let Some(ref d) = err.details {
                    ui.label(egui::RichText::new(d).font(mono(11.5)).color(INK2));
                }
                ui.add_space(4.0);
                if ui.button("Dismiss").clicked() {
                    dismissed = true;
                }
            });
        });
    dismissed
}

/// Renders an amber notice banner with any action button cleanly on its own row below the text
/// so wrapped prose never collides with the button at `1180x720` (`F7`).
fn draw_amber_banner(
    ui: &mut Ui,
    title: &str,
    message: &str,
    action: Option<(&str, bool)>,
    mut on_click: impl FnMut(),
) {
    Frame::new()
        .fill(SURFACE2)
        .stroke(Stroke::new(1.0, GOLD.gamma_multiply(0.7)))
        .corner_radius(6.0)
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.label(egui::RichText::new(title).font(semi(13.5)).color(GOLD));
                ui.label(egui::RichText::new(message).font(body(13.0)).color(INK2));
                if let Some((btn_label, enabled)) = action {
                    ui.add_space(6.0);
                    if ui
                        .add_enabled(
                            enabled,
                            egui::Button::new(
                                egui::RichText::new(btn_label).font(semi(12.5)).color(INK),
                            ),
                        )
                        .clicked()
                    {
                        on_click();
                    }
                }
            });
        });
}

/// Renders an orange status banner with any action button cleanly on its own row below the text (`F7`).
fn draw_info_banner(
    ui: &mut Ui,
    title: &str,
    message: &str,
    action: Option<(&str, bool)>,
    mut on_click: impl FnMut(),
) {
    Frame::new()
        .fill(ORANGE_BG)
        .stroke(Stroke::new(1.0, ORANGE))
        .corner_radius(6.0)
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.label(egui::RichText::new(title).font(semi(13.5)).color(ORANGE_HI));
                ui.label(egui::RichText::new(message).font(body(13.0)).color(INK));
                if let Some((btn_label, enabled)) = action {
                    ui.add_space(6.0);
                    if ui
                        .add_enabled(
                            enabled,
                            egui::Button::new(
                                egui::RichText::new(btn_label).font(semi(12.5)).color(INK),
                            ),
                        )
                        .clicked()
                    {
                        on_click();
                    }
                }
            });
        });
}

fn draw_no_profile_state(app: &mut App, ui: &mut Ui) {
    section_frame().show(ui, |ui| {
        ui.label(
            egui::RichText::new("WEEKLY PLAN")
                .font(display(13.0))
                .color(ORANGE),
        );
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new("Load a /simc profile to build your Weekly Plan")
                .font(semi(16.0))
                .color(INK),
        );
        ui.label(
            egui::RichText::new(
                "Type /simc in World of Warcraft (with Great Vault open if you want Vault choices parsed automatically), then paste it on the Sim & Import tab.",
            )
            .font(body(13.5))
            .color(INK2),
        );
        ui.add_space(8.0);
        if ui
            .button(
                egui::RichText::new("Open Sim & Import (Ctrl+6)")
                    .font(semi(13.5))
                    .color(ORANGE_HI),
            )
            .clicked()
        {
            app.tab = Tab::Sim;
        }
    });
}

fn draw_header_card(app: &mut App, ui: &mut Ui, parsed: &ParsedSimc, char_key: &str) {
    let eff_loot = app.effective_loot_spec(parsed);
    let current_override = app
        .weekly_plan_store
        .characters
        .get(char_key)
        .and_then(|c| c.loot_spec_override.clone());
    let auto_spec = parsed
        .loot_spec
        .as_deref()
        .unwrap_or(parsed.spec.as_str())
        .to_string();

    section_frame().show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new(&parsed.character_name)
                    .font(display(18.0))
                    .color(class_color(&parsed.class_display)),
            );
            ui.label(
                egui::RichText::new(parsed.full_spec_display())
                    .font(semi(13.5))
                    .color(INK2),
            );
            if let Some(ilvl) = parsed.avg_ilvl {
                ui.label(
                    egui::RichText::new(format!("ilvl {ilvl}"))
                        .font(monob(12.0))
                        .color(INFO),
                );
            }
            ui.label(
                egui::RichText::new(format!("Focus: {}", app.focus.label()))
                    .font(monob(12.0))
                    .color(ORANGE_HI),
            );

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let mut selected_override = current_override.clone();
                let selected_label = match &selected_override {
                    Some(tok) => {
                        format!("Override: {}", spec_display_name(&parsed.class_token, tok))
                    }
                    None => format!(
                        "Auto ({})",
                        spec_display_name(&parsed.class_token, &auto_spec)
                    ),
                };
                egui::ComboBox::from_id_salt(("wp-loot-spec", char_key))
                    .selected_text(selected_label)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut selected_override,
                            None,
                            format!(
                                "Auto ({})",
                                spec_display_name(&parsed.class_token, &auto_spec)
                            ),
                        );
                        for sp in WOW_SPECS
                            .iter()
                            .filter(|s| s.class_token == parsed.class_token)
                        {
                            ui.selectable_value(
                                &mut selected_override,
                                Some(sp.spec_token.to_string()),
                                sp.full_display,
                            );
                        }
                    });
                if selected_override != current_override {
                    let entry = app
                        .weekly_plan_store
                        .characters
                        .entry(char_key.to_string())
                        .or_default();
                    entry.loot_spec_override = selected_override;
                    app.save_weekly_plan_store();
                }
                ui.label(
                    egui::RichText::new(format!(
                        "Loot Spec ({}):",
                        spec_display_name(&parsed.class_token, &eff_loot)
                    ))
                    .font(semi(12.5))
                    .color(INK2),
                );
            });
        });
    });
}

fn spec_display_name(class_token: &str, spec_token: &str) -> String {
    engine::wow::lookup_spec(class_token, spec_token)
        .map(|s| s.full_display.to_string())
        .unwrap_or_else(|| spec_token.to_string())
}

fn draw_vault_section(
    app: &mut App,
    ui: &mut Ui,
    parsed: &ParsedSimc,
    char_key: &str,
    controls_locked: bool,
) {
    let effective_vault = app.effective_vault_items(parsed);
    let from_simc = !parsed.vault_items.is_empty();
    let expected_fp = vault_input_fingerprint(parsed, &effective_vault, app.focus);
    let saved_result = app
        .weekly_plan_results
        .get(&(char_key.to_string(), WeeklyPlanSimKind::Vault))
        .cloned();

    section_frame().show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("1. GREAT VAULT")
                    .font(display(13.5))
                    .color(ORANGE),
            );
            ui.label(
                egui::RichText::new(if effective_vault.is_empty() {
                    "No Vault choices loaded".to_string()
                } else {
                    format!(
                        "{} choice{} ({})",
                        effective_vault.len(),
                        if effective_vault.len() == 1 { "" } else { "s" },
                        if from_simc { "from /simc" } else { "manual paste" }
                    )
                })
                .font(mono(12.0))
                .color(INK2),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let can_run =
                    !controls_locked && !effective_vault.is_empty() && app.simc_ready();
                if ui
                    .add_enabled(
                        can_run,
                        egui::Button::new(
                            egui::RichText::new("Run Great Vault Sim")
                                .font(semi(12.5))
                                .color(INK),
                        ),
                    )
                    .on_disabled_hover_text(if controls_locked {
                        "Wait for the active job to finish."
                    } else if effective_vault.is_empty() {
                        "Paste Great Vault choices first."
                    } else {
                        copy::ERR_MISSING_SIMC
                    })
                    .clicked()
                {
                    app.try_start_weekly_plan_sim(WeeklyPlanSimKind::Vault, ui.ctx());
                }
            });
        });

        ui.add_space(6.0);

        // State 2: No Vault choices -> ephemeral manual paste draft + Parse Vault button (`F4`).
        if effective_vault.is_empty() {
            ui.label(
                egui::RichText::new(
                    "No ### Weekly Reward Choices block found in /simc. Open your Great Vault before running /simc, or paste Vault item lines below:",
                )
                .font(body(13.0))
                .color(INK2),
            );
            let draft = app
                .manual_vault_draft
                .entry(char_key.to_string())
                .or_default();
            ui.add(
                egui::TextEdit::multiline(draft)
                    .desired_rows(4)
                    .desired_width(f32::INFINITY)
                    .font(mono(12.0))
                    .hint_text("# Vault Ring (334)\n# finger1=,id=251020,bonus_id=12854"),
            );
            ui.horizontal(|ui| {
                if ui
                    .button(egui::RichText::new("Parse Vault").font(semi(12.5)).color(INK))
                    .clicked()
                {
                    let parsed_count = commit_manual_vault_draft(app, char_key);
                    if parsed_count == 0 {
                        app.toast_warning(
                            ui,
                            "No valid Vault item lines found in pasted text".into(),
                        );
                    } else {
                        app.toast(ui, format!("Parsed {parsed_count} Great Vault choice(s)"));
                    }
                }
            });
        } else if !from_simc {
            ui.horizontal(|ui| {
                if ui.small_button("Clear manual Vault paste").clicked() {
                    if let Some(entry) = app.weekly_plan_store.characters.get_mut(char_key) {
                        entry.manual_vault_text.clear();
                    }
                    app.manual_vault_draft.remove(char_key);
                    app.save_weekly_plan_store();
                }
            });
        }

        // State 6: Saved Vault result & staleness guard (`F2`).
        if let Some(ref res) = saved_result {
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(format!(
                    "Last Vault sim: {} · Focus: {}",
                    res.generated_at_ymd, res.focus
                ))
                .font(mono(11.5))
                .color(MUTED),
            );

            if !result_matches_fingerprint(res, &expected_fp) {
                ui.add_space(4.0);
                draw_amber_banner(
                    ui,
                    "Vault result is stale",
                    &format!(
                        "Stale — profile, Vault choices, or focus changed since {} ({}). Re-run Great Vault Sim to update.",
                        res.generated_at_ymd, res.focus
                    ),
                    None,
                    || {},
                );
                return;
            }

            let (verdict, sorted) = evaluate_vault_result(res);
            match verdict {
                VaultVerdict::Winner {
                    ref entry,
                    runner_up_gap_dps,
                } => {
                    Frame::new()
                        .fill(ORANGE_BG)
                        .stroke(Stroke::new(1.5, ORANGE))
                        .corner_radius(5.0)
                        .inner_margin(Margin::same(10))
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    egui::RichText::new("VAULT WINNER")
                                        .font(monob(11.5))
                                        .color(ORANGE_HI),
                                );
                                ui.label(
                                    egui::RichText::new(&entry.label)
                                        .font(semi(14.5))
                                        .color(INK),
                                );
                                ui.label(
                                    egui::RichText::new(format!(
                                        "+{:.0} DPS ({})",
                                        entry.real_gain,
                                        slot_label(&entry.slot)
                                    ))
                                    .font(monob(13.0))
                                    .color(WIN),
                                );
                                if let Some(gap) = runner_up_gap_dps {
                                    ui.label(
                                        egui::RichText::new(format!("(+{gap:.0} ahead of #2)"))
                                            .font(mono(12.0))
                                            .color(INK2),
                                    );
                                }
                            });
                        });
                }
                VaultVerdict::TakeTokens => {
                    Frame::new()
                        .fill(SURFACE2)
                        .stroke(Stroke::new(1.0, WIN_BORDER))
                        .corner_radius(5.0)
                        .inner_margin(Margin::same(10))
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new("Verdict: Take Tokens")
                                    .font(semi(14.0))
                                    .color(WIN),
                            );
                            ui.label(
                                egui::RichText::new(
                                    "All Vault choices were legally simulated and none beat the 2σ sim-noise threshold.",
                                )
                                .font(body(12.5))
                                .color(INK2),
                            );
                        });
                }
                VaultVerdict::InconclusiveWithSkipped => {
                    Frame::new()
                        .fill(SURFACE2)
                        .stroke(Stroke::new(1.0, GOLD))
                        .corner_radius(5.0)
                        .inner_margin(Margin::same(10))
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(
                                    "Inconclusive — Take Tokens suppressed because one or more choices were skipped",
                                )
                                .font(semi(13.5))
                                .color(GOLD),
                            );
                        });
                }
                VaultVerdict::NoChoices => {
                    ui.label(
                        egui::RichText::new(
                            "No Great Vault choices were simulated in the last run.",
                        )
                        .font(body(12.5))
                        .color(MUTED),
                    );
                }
            }

            // Skipped Vault choices warning (WP-F6, DN1).
            if !res.skipped_choices.is_empty() {
                ui.add_space(6.0);
                Frame::new()
                    .fill(WELL)
                    .stroke(Stroke::new(1.0, GOLD.gamma_multiply(0.7)))
                    .corner_radius(4.0)
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        ui.label(
                            egui::RichText::new(format!(
                                "Skipped Vault choices ({} — Take Tokens suppressed):",
                                res.skipped_choices.len()
                            ))
                            .font(semi(12.5))
                            .color(GOLD),
                        );
                        for sk in &res.skipped_choices {
                            ui.label(
                                egui::RichText::new(format!(
                                    "• {} [{}]: {}",
                                    sk.name,
                                    slot_label(&sk.slot),
                                    sk.reason
                                ))
                                .font(body(12.0))
                                .color(INK2),
                            );
                        }
                    });
            }

            // Ranked choices list.
            if !sorted.is_empty() {
                ui.add_space(6.0);
                egui::Grid::new(("wp-vault-grid", char_key))
                    .num_columns(4)
                    .striped(true)
                    .spacing([16.0, 4.0])
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new("CHOICE").font(semi(11.0)).color(MUTED));
                        ui.label(egui::RichText::new("SLOT").font(semi(11.0)).color(MUTED));
                        ui.label(egui::RichText::new("GAIN").font(semi(11.0)).color(MUTED));
                        ui.label(egui::RichText::new("SIGNAL").font(semi(11.0)).color(MUTED));
                        ui.end_row();

                        for e in &sorted {
                            ui.label(egui::RichText::new(&e.label).font(body(13.0)).color(INK));
                            ui.label(
                                egui::RichText::new(slot_label(&e.slot))
                                    .font(mono(12.0))
                                    .color(INK2),
                            );
                            let (dps_txt, dps_col, sig_txt, sig_col) = if e.real_gain > 0.0 {
                                (
                                    format!("+{:.0} DPS", e.real_gain),
                                    WIN,
                                    "Real gain",
                                    WIN,
                                )
                            } else if e.delta_dps > 0.0 {
                                (
                                    format!("+{:.0} DPS", e.delta_dps),
                                    MUTED,
                                    "Within sim noise",
                                    MUTED,
                                )
                            } else {
                                (
                                    format!("{:+.0} DPS", e.delta_dps),
                                    LOSS,
                                    "Downgrade",
                                    LOSS,
                                )
                            };
                            ui.label(egui::RichText::new(dps_txt).font(monob(12.0)).color(dps_col));
                            ui.label(egui::RichText::new(sig_txt).font(mono(11.5)).color(sig_col));
                            ui.end_row();
                        }
                    });
            }
        }
    });
}

fn draw_mplus_section(
    app: &mut App,
    ui: &mut Ui,
    parsed: &ParsedSimc,
    char_key: &str,
    controls_locked: bool,
) {
    let eff_loot = app.effective_loot_spec(parsed);
    let catalog = app.raidbots_catalog();
    let pools = catalog
        .as_deref()
        .map(|cat| cat.mplus_dungeon_pools(parsed, &eff_loot));

    // Read precomputed off-UI-thread DroptimizerRunInfo from RunData (`F1`: zero UI-thread disk I/O).
    let mplus_result = if let Some(ch) = app.chars.iter().find(|c| c.key == char_key) {
        let candidates: Vec<_> = ch
            .runs
            .iter()
            .map(|r| (&r.run, &r.report, r.droptimizer_info.clone()))
            .collect();
        if let Some(best_idx) = select_latest_droptimizer_index(&candidates, app.focus) {
            let (_, report, info) = &candidates[best_idx];
            let run_info = info.as_ref().expect("selected run has DroptimizerRunInfo");
            MplusPlanResult::Ranked(rank_mplus_dungeons(
                report,
                run_info,
                app.focus,
                &eff_loot,
                pools.as_ref(),
            ))
        } else {
            MplusPlanResult::NoDroptimizerRun
        }
    } else {
        MplusPlanResult::NoDroptimizerRun
    };

    section_frame().show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("2. MYTHIC+ DUNGEON EXPECTED VALUE")
                    .font(display(13.5))
                    .color(ORANGE),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let can_run = !controls_locked && app.simc_ready() && app.raidbots_files_ready();
                if ui
                    .add_enabled(
                        can_run,
                        egui::Button::new(
                            egui::RichText::new("Run Droptimizer")
                                .font(semi(12.5))
                                .color(INK),
                        ),
                    )
                    .clicked()
                {
                    app.try_start_droptimizer_from_weekly_plan(ui.ctx());
                }
            });
        });

        // State 3: Uncached Raidbots pool -> Top Gain (EV pending) + Download Raidbots Data button.
        if pools.is_none() {
            ui.add_space(6.0);
            let dl_ctx = ui.ctx().clone();
            draw_amber_banner(
                ui,
                "Top Gain (EV pending — Raidbots item pool uncached)",
                "Download Raidbots Data to compute per-dungeon drop pool denominators (N_pool) and Expected Value per timed key.",
                Some((
                    if app.is_downloading() {
                        copy::STATUS_DOWNLOADING
                    } else {
                        copy::BTN_DOWNLOAD_RAIDBOTS_DATA
                    },
                    !app.is_downloading() && !app.install_in_progress && app.root.is_some(),
                )),
                || app.begin_raidbots_download(&dl_ctx),
            );
        }

        ui.add_space(6.0);
        match mplus_result {
            MplusPlanResult::NoDroptimizerRun => {
                ui.label(
                    egui::RichText::new("No M+ Droptimizer run yet for this character and focus.")
                        .font(semi(13.5))
                        .color(INK2),
                );
                ui.label(
                    egui::RichText::new(
                        "Click Run Droptimizer above to simulate all active Season 2 Mythic+ drops under your effective loot spec.",
                    )
                    .font(body(12.5))
                    .color(MUTED),
                );
            }
            MplusPlanResult::Ranked(plan) => {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new(format!("Run: {}", plan.run_id))
                            .font(mono(11.5))
                            .color(INK2),
                    );
                    if let Some(ilvl) = plan.drop_ilvl {
                        ui.label(
                            egui::RichText::new(format!("Drop ilvl {ilvl}"))
                                .font(monob(11.5))
                                .color(INFO),
                        );
                    }
                    if let Some(ref sspec) = plan.simmed_spec {
                        ui.label(
                            egui::RichText::new(format!(
                                "Simmed spec: {}",
                                spec_display_name(&parsed.class_token, sspec)
                            ))
                            .font(mono(11.5))
                            .color(INK2),
                        );
                    }
                    if plan.mode == MplusRankingMode::TopGainFallback {
                        ui.label(
                            egui::RichText::new("Mode: Top Gain fallback")
                                .font(monob(11.5))
                                .color(GOLD),
                        );
                    }
                });

                if plan.spec_differs || plan.total_not_simmed > 0 {
                    ui.add_space(4.0);
                    let banner_msg = if plan.spec_differs {
                        format!(
                            "Loot spec differs from Droptimizer run ({} items not simmed). Click Run Droptimizer to sim for {}.",
                            plan.total_not_simmed,
                            spec_display_name(&parsed.class_token, &plan.effective_spec)
                        )
                    } else {
                        format!(
                            "{} eligible loot-pool item(s) were not present in the latest Droptimizer run.",
                            plan.total_not_simmed
                        )
                    };
                    draw_amber_banner(
                        ui,
                        "Droptimizer loot-pool coverage notice",
                        &banner_msg,
                        None,
                        || {},
                    );
                }

                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(
                        "Assumes 2 drops per 5-player timed key (0.40 drop chance per player; Any-Upgrade % <= 40.0%). Only real gains above 2σ sim noise count toward EV.",
                    )
                    .font(body(11.5))
                    .color(MUTED),
                );
                ui.add_space(4.0);

                egui::Grid::new(("wp-mplus-grid", char_key))
                    .num_columns(6)
                    .striped(true)
                    .spacing([14.0, 4.0])
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new("DUNGEON").font(semi(11.0)).color(MUTED));
                        ui.label(egui::RichText::new("EV / RUN").font(semi(11.0)).color(MUTED));
                        ui.label(
                            egui::RichText::new("ANY-UPGRADE %")
                                .font(semi(11.0))
                                .color(MUTED),
                        );
                        ui.label(egui::RichText::new("TOP GAIN").font(semi(11.0)).color(MUTED));
                        ui.label(egui::RichText::new("POOL").font(semi(11.0)).color(MUTED));
                        ui.label(egui::RichText::new("STATUS").font(semi(11.0)).color(MUTED));
                        ui.end_row();

                        for d in &plan.dungeons {
                            ui.label(egui::RichText::new(&d.dungeon).font(body(13.0)).color(INK));
                            let ev_txt = if plan.mode == MplusRankingMode::ExpectedValue {
                                format!("+{:.0} DPS", d.ev_per_run)
                            } else {
                                "EV pending".to_string()
                            };
                            ui.label(
                                egui::RichText::new(ev_txt).font(monob(12.0)).color(
                                    if d.ev_per_run > 0.0 { WIN } else { MUTED },
                                ),
                            );
                            let chance_txt = if plan.mode == MplusRankingMode::ExpectedValue {
                                format!(
                                    "{:.1}% ({}/{})",
                                    d.any_upgrade_chance * 100.0,
                                    d.upgrade_count,
                                    d.pool_size
                                )
                            } else {
                                "—".to_string()
                            };
                            ui.label(egui::RichText::new(chance_txt).font(mono(12.0)).color(INK2));
                            let top_txt = if d.top_gain_dps > 0.0 {
                                match &d.top_item_name {
                                    Some(n) => format!("+{:.0} ({n})", d.top_gain_dps),
                                    None => format!("+{:.0} DPS", d.top_gain_dps),
                                }
                            } else {
                                "—".to_string()
                            };
                            ui.label(egui::RichText::new(top_txt).font(mono(12.0)).color(INK2));
                            ui.label(
                                egui::RichText::new(if d.pool_size > 0 {
                                    d.pool_size.to_string()
                                } else {
                                    "—".to_string()
                                })
                                .font(mono(12.0))
                                .color(MUTED),
                            );
                            let st_col = match d.status {
                                GainNoiseStatus::RealGain => WIN,
                                GainNoiseStatus::WithinSimNoise => MUTED,
                                GainNoiseStatus::NoUpgrade => INK3,
                            };
                            ui.label(
                                egui::RichText::new(d.status.label())
                                    .font(mono(11.5))
                                    .color(st_col),
                            );
                            ui.end_row();
                        }
                    });
            }
        }
    });
}

fn draw_crest_section(
    app: &mut App,
    ui: &mut Ui,
    parsed: &ParsedSimc,
    char_key: &str,
    controls_locked: bool,
) {
    let (mut balances, is_override) = app.effective_mistcrests(parsed);
    let has_simc_currencies = parsed.upgrade_currencies.is_some();
    let expected_fp = crest_input_fingerprint(parsed, app.focus);
    let saved_result = app
        .weekly_plan_results
        .get(&(char_key.to_string(), WeeklyPlanSimKind::Crests))
        .cloned();

    section_frame().show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("3. MISTCREST UPGRADES (+1 RANK)")
                    .font(display(13.5))
                    .color(ORANGE),
            );
            let source_badge = if is_override {
                ("Manual override", GOLD)
            } else if has_simc_currencies {
                ("Prefilled from /simc", WIN)
            } else {
                ("Manual entry", INK2)
            };
            ui.label(
                egui::RichText::new(source_badge.0)
                    .font(monob(11.5))
                    .color(source_badge.1),
            );
            if is_override && ui.small_button("Reset to /simc").clicked() {
                if let Some(st) = app.weekly_plan_store.characters.get_mut(char_key) {
                    st.mistcrests_override = None;
                }
                app.save_weekly_plan_store();
                (balances, _) = app.effective_mistcrests(parsed);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let can_run = !controls_locked
                    && app.simc_ready()
                    && app.has_bonuses
                    && app.upgrade_catalog.is_some();
                if ui
                    .add_enabled(
                        can_run,
                        egui::Button::new(
                            egui::RichText::new("Run Crest Upgrade Sim")
                                .font(semi(12.5))
                                .color(INK),
                        ),
                    )
                    .on_disabled_hover_text(if controls_locked {
                        "Wait for the active job to finish."
                    } else if !app.has_bonuses || app.upgrade_catalog.is_none() {
                        "Download Raidbots Data (rb_bonuses.json) first."
                    } else {
                        copy::ERR_MISSING_SIMC
                    })
                    .clicked()
                {
                    app.try_start_weekly_plan_sim(WeeklyPlanSimKind::Crests, ui.ctx());
                }
            });
        });

        ui.add_space(6.0);

        // Editable 5-tier Mistcrest balance controls (zero Valorstones).
        let mut edited = false;
        ui.horizontal_wrapped(|ui| {
            for (cid, short_label, _) in MISTCREST_DEFS {
                let mut val = balances.get(cid).unwrap_or(0);
                ui.label(egui::RichText::new(short_label).font(semi(12.0)).color(INK2));
                let drag = ui.add(
                    egui::DragValue::new(&mut val)
                        .range(0..=99_999)
                        .speed(1.0),
                );
                if drag.changed() {
                    balances.set(cid, val);
                    edited = true;
                }
                ui.add_space(6.0);
            }
        });
        if edited {
            app.weekly_plan_store
                .characters
                .entry(char_key.to_string())
                .or_default()
                .mistcrests_override = Some(balances);
            app.save_weekly_plan_store();
        }

        ui.add_space(4.0);
        ui.label(
            egui::RichText::new(
                "Flat 20 Mistcrests per +1 rank used as a conservative upper bound (high-watermark discounted slots may cost less in-game). Evaluates +1 rank per equipped combat slot (max 16 profilesets).",
            )
            .font(body(11.5))
            .color(MUTED),
        );

        if let Some(ref res) = saved_result {
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(format!(
                    "Last Crest sim: {} · Focus: {}",
                    res.generated_at_ymd, res.focus
                ))
                .font(mono(11.5))
                .color(MUTED),
            );

            if !result_matches_fingerprint(res, &expected_fp) {
                ui.add_space(4.0);
                draw_amber_banner(
                    ui,
                    "Crest Upgrade result is stale",
                    &format!(
                        "Stale — equipped gear, profile, or focus changed since {} ({}). Re-run Crest Upgrade Sim to update.",
                        res.generated_at_ymd, res.focus
                    ),
                    None,
                    || {},
                );
                return;
            }

            let plan = allocate_crest_upgrades(&res.entries, balances);
            if plan.rows.is_empty() {
                ui.label(
                    egui::RichText::new(
                        "All equipped combat slots are max rank (6/6) or non-upgradeable.",
                    )
                    .font(body(12.5))
                    .color(MUTED),
                );
            } else {
                egui::Grid::new(("wp-crest-grid", char_key))
                    .num_columns(5)
                    .striped(true)
                    .spacing([14.0, 4.0])
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new("UPGRADE").font(semi(11.0)).color(MUTED));
                        ui.label(
                            egui::RichText::new("REAL DPS / 20")
                                .font(semi(11.0))
                                .color(MUTED),
                        );
                        ui.label(egui::RichText::new("GAIN").font(semi(11.0)).color(MUTED));
                        ui.label(egui::RichText::new("COST").font(semi(11.0)).color(MUTED));
                        ui.label(egui::RichText::new("STATUS").font(semi(11.0)).color(MUTED));
                        ui.end_row();

                        for row in &plan.rows {
                            ui.label(
                                egui::RichText::new(&row.entry.label)
                                    .font(body(13.0))
                                    .color(INK),
                            );
                            ui.label(
                                egui::RichText::new(if row.real_dps_per_20 > 0.0 {
                                    format!("+{:.0}", row.real_dps_per_20)
                                } else {
                                    "—".to_string()
                                })
                                .font(monob(12.0))
                                .color(if row.real_dps_per_20 > 0.0 {
                                    WIN
                                } else {
                                    MUTED
                                }),
                            );
                            ui.label(
                                egui::RichText::new(format!("{:+.0} DPS", row.entry.delta_dps))
                                    .font(mono(12.0))
                                    .color(if row.entry.real_gain > 0.0 {
                                        WIN
                                    } else if row.entry.delta_dps > 0.0 {
                                        MUTED
                                    } else {
                                        LOSS
                                    }),
                            );
                            let cname = mistcrest_name(row.entry.currency_id)
                                .unwrap_or("Mistcrest")
                                .replace(" Mistcrest", "");
                            ui.label(
                                egui::RichText::new(format!("{} {}", row.entry.cost, cname))
                                    .font(mono(12.0))
                                    .color(INK2),
                            );
                            let (st_txt, st_col) = match row.status {
                                CrestAllocationStatus::AffordableNow => {
                                    ("Affordable now".to_string(), WIN)
                                }
                                CrestAllocationStatus::SaveNext { short_by } => {
                                    (format!("Need {short_by} more"), GOLD)
                                }
                                CrestAllocationStatus::WithinSimNoise => {
                                    ("Within sim noise".to_string(), MUTED)
                                }
                                CrestAllocationStatus::NoUpgrade => {
                                    ("No upgrade".to_string(), LOSS)
                                }
                            };
                            ui.label(egui::RichText::new(st_txt).font(monob(11.5)).color(st_col));
                            ui.end_row();
                        }
                    });

                ui.add_space(6.0);
                let rem = plan.remaining_balances;
                ui.label(
                    egui::RichText::new(format!(
                        "Unallocated balance after +1 rank: Adv {} · Vet {} · Champ {} · Hero {} · Myth {}",
                        rem.get(CURRENCY_ADVENTURER_MISTCREST).unwrap_or(0),
                        rem.get(CURRENCY_VETERAN_MISTCREST).unwrap_or(0),
                        rem.get(CURRENCY_CHAMPION_MISTCREST).unwrap_or(0),
                        rem.get(CURRENCY_HERO_MISTCREST).unwrap_or(0),
                        rem.get(CURRENCY_MYTH_MISTCREST).unwrap_or(0),
                    ))
                    .font(mono(11.5))
                    .color(INK2),
                );
            }
        } else {
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(
                    "Run Crest Upgrade Sim to rank equipped slots by real DPS per 20 Mistcrests.",
                )
                .font(body(12.5))
                .color(MUTED),
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{App, PAD, RAIL_W, TOP_H};
    use crate::app_state::{Tab, WorkspaceState};
    use crate::draw::at;
    use crate::engine_mgr;
    use crate::model::{CharData, Msg, Snapshot};
    use crate::sim_view::{ErrorKind, InlineError};
    use eframe::egui::{self, Shape, pos2};
    use engine::weekly_plan::{
        CharacterWeeklyState, MistcrestBalances, SkippedVaultChoice, WEEKLY_PLAN_RESULT_VERSION,
        WeeklyPlanEntry, WeeklyPlanSimResult,
    };
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::mpsc::channel;

    fn make_headless_app(state: WorkspaceState) -> App {
        App::from_state_for_test(state)
    }

    fn collect_shape_text(shape: &Shape, out: &mut Vec<String>) {
        match shape {
            Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
            Shape::Vec(children) => {
                for ch in children {
                    collect_shape_text(ch, out);
                }
            }
            _ => {}
        }
    }

    fn collect_rendered_text(out: &egui::FullOutput) -> String {
        let mut texts = Vec::new();
        for cs in &out.shapes {
            collect_shape_text(&cs.shape, &mut texts);
        }
        texts.join("\n")
    }

    fn run_page_frame(
        ctx: &egui::Context,
        app: &mut App,
        size: egui::Vec2,
        raw_extra: egui::RawInput,
    ) -> String {
        let mut raw = raw_extra;
        raw.screen_rect = Some(Rect::from_min_size(pos2(0.0, 0.0), size));
        let mut out = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default()
                .frame(Frame::new().fill(BG))
                .show(ui, |ui| {
                    let full = ui.max_rect();
                    let main =
                        Rect::from_min_max(full.min, pos2(full.right() - RAIL_W, full.bottom()));
                    let body = Rect::from_min_max(
                        pos2(main.left() + PAD, main.top() + TOP_H),
                        pos2(main.right() - PAD, main.bottom() - PAD),
                    );
                    at(ui, body, |ui| draw_weekly_plan_page(app, ui, body));
                });
        });
        out.textures_delta.clear();
        collect_rendered_text(&out)
    }

    #[test]
    fn f3_wp_f9_wp_f3_zero_character_routing_renders_states_1_2_and_5_text_and_buttons() {
        let ctx = egui::Context::default();
        install(&ctx);
        let mut state = WorkspaceState::default();
        state.chars.clear();
        state.loaded = true;
        state.tab = Tab::Overview;
        state.has_bonuses = false;
        state.root = Some(PathBuf::from("."));
        state.app_data = std::env::temp_dir().join(format!(
            "nem_sim_coach_wp_ui_zero_char_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&state.app_data);
        std::fs::create_dir_all(&state.app_data).unwrap();

        let mut app = make_headless_app(state);
        assert!(app.chars.is_empty());

        // 1. Ctrl+7 from Overview with zero characters must route to Weekly Plan and render
        // State 1 onboarding + State 5 missing-bonuses banner & Download Raidbots Data button.
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1180.0, 720.0))),
            ..Default::default()
        };
        raw.events
            .push(egui::Event::ModifiersChanged(egui::Modifiers::COMMAND));
        raw.events.push(egui::Event::Key {
            key: egui::Key::Num7,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        });
        let mut out = ctx.run_ui(raw, |ui| {
            app.run_ui_for_test(ui);
        });
        out.textures_delta.clear();
        assert_eq!(app.tab, Tab::WeeklyPlan);
        let text_state1 = collect_rendered_text(&out);
        assert!(
            text_state1.contains("Load a /simc profile to build your Weekly Plan"),
            "State 1 headline must render when chars.is_empty() and no /simc loaded:\n{text_state1}"
        );
        assert!(
            text_state1.contains("Open Sim & Import (Ctrl+6)"),
            "State 1 must render Sim & Import button"
        );
        assert!(
            text_state1.contains("Upgrade-track data (rb_bonuses.json) is not downloaded yet"),
            "State 5 missing-bonuses banner must render when !has_bonuses"
        );
        assert!(
            text_state1.contains(copy::BTN_DOWNLOAD_RAIDBOTS_DATA),
            "State 5 must render Download Raidbots Data button"
        );
        assert!(
            !text_state1.contains(copy::BTN_RUN_LOCAL_SIM),
            "Zero-char Weekly Plan must NOT fall through to draw_sim_page"
        );

        // 2. Paste valid /simc with zero Vault items while chars.is_empty() -> State 2 renders!
        app.sim_ui.simc_text =
            "rogue=\"Nemreaper\"\nlevel=90\nspec=subtlety\n# upgrade_currencies=c:3445:120\nhead=,id=101,ilevel=321\n"
                .into();
        app.sim_ui.refresh_parsed_simc();
        assert!(app.chars.is_empty());
        assert_eq!(
            app.weekly_plan_char_key().as_deref(),
            Some("rogue/subtlety_nemreaper")
        );

        let raw2 = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1180.0, 720.0))),
            ..Default::default()
        };
        let mut out2 = ctx.run_ui(raw2, |ui| {
            app.run_ui_for_test(ui);
        });
        out2.textures_delta.clear();
        let text_state2 = collect_rendered_text(&out2);
        assert!(
            text_state2.contains("1. GREAT VAULT"),
            "State 2 must render Great Vault section when chars.is_empty()"
        );
        assert!(
            text_state2.contains("Parse Vault"),
            "State 2 must render manual Parse Vault button"
        );
        assert!(
            text_state2.contains("No ### Weekly Reward Choices block found in /simc"),
            "State 2 must explain manual Vault paste"
        );

        let _ = std::fs::remove_dir_all(&app.app_data);
    }

    #[test]
    fn g1_d1_canonical_keying_is_identical_before_after_discovery_and_never_leaks_across_chars() {
        let (tx, rx) = channel::<Msg>();
        let mut ws = WorkspaceState::default();
        ws.set_rx_for_test(rx);
        ws.chars.clear();
        ws.loaded = true;

        // (a) Before first run discovery: load Char A /simc and set Mistcrest override.
        let char_a_simc = "rogue=\"Nemreaper\"\nlevel=90\nspec=subtlety\n# upgrade_currencies=c:3445:100\nhead=,id=101,ilevel=321\n";
        ws.sim_ui.simc_text = char_a_simc.into();
        ws.sim_ui.refresh_parsed_simc();
        let key_before_discovery = ws.weekly_plan_char_key().expect("key before discovery");
        assert_eq!(key_before_discovery, "rogue/subtlety_nemreaper");

        ws.weekly_plan_store.characters.insert(
            key_before_discovery.clone(),
            CharacterWeeklyState {
                mistcrests_override: Some(MistcrestBalances {
                    hero: 500,
                    ..Default::default()
                }),
                loot_spec_override: Some("outlaw".into()),
                manual_vault_text: String::new(),
            },
        );

        // Simulate first run discovery publishing Char A into `ws.chars`.
        tx.send(Msg::Snapshot(Snapshot {
            chars: vec![CharData {
                key: "rogue/subtlety_nemreaper".into(),
                dir: PathBuf::new(),
                runs: Vec::new(),
            }],
            raidbots: true,
            has_bonuses: true,
            upgrade_catalog: None,
            weekly_plan_results: BTreeMap::new(),
        }))
        .unwrap();
        ws.poll();

        let key_after_discovery = ws.weekly_plan_char_key().expect("key after discovery");
        assert_eq!(
            key_before_discovery, key_after_discovery,
            "G1-D1: Weekly Plan key must be identical before and after first run discovery"
        );
        let parsed_a = ws.sim_ui.parsed_cache.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(ws.effective_mistcrests(parsed_a).0.hero, 500);
        assert!(ws.effective_mistcrests(parsed_a).1);

        // (b) While Char A is active in `ws.chars[0]`, paste Char B into `/simc` ->
        // key MUST switch to Char B and NEVER leak Char A's { hero: 500 } override onto Char B!
        let char_b_simc = "hunter=\"Nemranger\"\nlevel=90\nspec=marksmanship\n# upgrade_currencies=c:3445:80\nhead=,id=202,ilevel=321\n";
        ws.sim_ui.simc_text = char_b_simc.into();
        ws.sim_ui.refresh_parsed_simc();
        assert_eq!(ws.chars[ws.char_idx].key, "rogue/subtlety_nemreaper");
        assert_eq!(
            ws.weekly_plan_char_key().as_deref(),
            Some("hunter/marksmanship_nemranger"),
            "G1-D1: pasting Char B while Char A is active must key strictly by Char B's parsed slugs"
        );
        let parsed_b = ws.sim_ui.parsed_cache.as_ref().unwrap().as_ref().unwrap();
        let (bal_b, is_ovr_b) = ws.effective_mistcrests(parsed_b);
        assert!(!is_ovr_b, "Char A's override must NEVER leak onto Char B");
        assert_eq!(bal_b.hero, 80, "Char B must read its own /simc currencies");
    }

    #[test]
    fn f2_f5_stale_results_hidden_fresh_results_show_date_and_focus_and_errors_render() {
        let ctx = egui::Context::default();
        install(&ctx);
        let mut state = WorkspaceState::default();
        state.tab = Tab::WeeklyPlan;
        state.has_bonuses = false;
        state.weekly_plan_store_warning = Some("Recovered from corrupt store".into());
        state.sim_ui.setup_error = Some(InlineError {
            message: "Setup download failed on Weekly Plan".into(),
            details: None,
            kind: ErrorKind::Download,
        });
        state.sim_ui.local_error = Some(InlineError {
            message: "Local Droptimizer failed on Weekly Plan".into(),
            details: None,
            kind: ErrorKind::SimProcess,
        });
        state.sim_ui.simc_text = r#"
rogue="Nemreaper"
level=90
spec=subtlety
# upgrade_currencies=c:3442:40/c:3445:120/c:3446:40
head=,id=101,bonus_id=12841,ilevel=305

### Weekly Reward Choices
# Mythic Band (334)
# finger1=,id=251020,bonus_id=12854
### End of Weekly Reward Choices
"#
        .into();
        state.sim_ui.refresh_parsed_simc();
        let parsed = state
            .sim_ui
            .parsed_cache
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .clone();
        let key = state.weekly_plan_char_key().unwrap();

        // 1. Stale Vault & Crest results (mismatched fingerprint) -> MUST hide verdicts & show Stale!
        state.weekly_plan_results.insert(
            (key.clone(), WeeklyPlanSimKind::Vault),
            WeeklyPlanSimResult {
                version: WEEKLY_PLAN_RESULT_VERSION,
                kind: WeeklyPlanSimKind::Vault,
                char_key: key.clone(),
                generated_at_ymd: "2026-12-19".into(),
                focus: "raid".into(),
                input_fingerprint: "v1:stale00000000001".into(),
                simc_version: Some("1210-01".into()),
                loot_spec: Some("subtlety".into()),
                skipped_choices: vec![SkippedVaultChoice {
                    name: "Skipped Off-Hand".into(),
                    slot: "off_hand".into(),
                    item_id: 251099,
                    reason: "Illegal with 2H".into(),
                }],
                entries: vec![WeeklyPlanEntry {
                    label: "Old Stale Mythic Band".into(),
                    slot: "finger1".into(),
                    item_id: 251020,
                    delta_dps: 850.0,
                    sigma: 0.1,
                    real_gain: 850.0,
                    cost: 0,
                    currency_id: 0,
                    allocation: None,
                }],
            },
        );
        state.weekly_plan_results.insert(
            (key.clone(), WeeklyPlanSimKind::Crests),
            WeeklyPlanSimResult {
                version: WEEKLY_PLAN_RESULT_VERSION,
                kind: WeeklyPlanSimKind::Crests,
                char_key: key.clone(),
                generated_at_ymd: "2026-12-19".into(),
                focus: "raid".into(),
                input_fingerprint: String::new(), // legacy empty fingerprint -> stale!
                simc_version: Some("1210-01".into()),
                loot_spec: Some("subtlety".into()),
                skipped_choices: Vec::new(),
                entries: vec![WeeklyPlanEntry {
                    label: "Old Stale Crest Row".into(),
                    slot: "head".into(),
                    item_id: 101,
                    delta_dps: 500.0,
                    sigma: 0.1,
                    real_gain: 500.0,
                    cost: 20,
                    currency_id: CURRENCY_HERO_MISTCREST,
                    allocation: None,
                }],
            },
        );

        let mut app = make_headless_app(state);
        let stale_txt = run_page_frame(
            &ctx,
            &mut app,
            vec2(1180.0, 1400.0),
            egui::RawInput::default(),
        );

        // F5: setup_error and local_error must render prominently on Weekly Plan.
        assert!(stale_txt.contains("Setup download failed on Weekly Plan"));
        assert!(stale_txt.contains("Local Droptimizer failed on Weekly Plan"));
        // F2: Stale prompt shown with old date/focus, and stale winner/crest rows HIDDEN!
        assert!(
            stale_txt.contains(
                "Stale — profile, Vault choices, or focus changed since 2026-12-19 (raid)"
            )
        );
        assert!(
            stale_txt.contains(
                "Stale — equipped gear, profile, or focus changed since 2026-12-19 (raid)"
            )
        );
        assert!(!stale_txt.contains("VAULT WINNER"));
        assert!(!stale_txt.contains("Old Stale Mythic Band"));
        assert!(!stale_txt.contains("Old Stale Crest Row"));

        // 2. Matching fingerprints -> fresh Vault Winner + Crest row + date/focus render cleanly!
        let v_fp = vault_input_fingerprint(&parsed, &parsed.vault_items, app.focus);
        let c_fp = crest_input_fingerprint(&parsed, app.focus);
        if let Some(v) = app
            .weekly_plan_results
            .get_mut(&(key.clone(), WeeklyPlanSimKind::Vault))
        {
            v.generated_at_ymd = "2026-12-26".into();
            v.focus = "m+".into();
            v.input_fingerprint = v_fp;
            v.entries[0].label = "Fresh Mythic Band".into();
        }
        if let Some(c) = app
            .weekly_plan_results
            .get_mut(&(key, WeeklyPlanSimKind::Crests))
        {
            c.generated_at_ymd = "2026-12-26".into();
            c.focus = "m+".into();
            c.input_fingerprint = c_fp;
            c.entries[0].label = "Head: Hero 1/6 -> Hero 2/6".into();
        }

        let fresh_txt = run_page_frame(
            &ctx,
            &mut app,
            vec2(1180.0, 1600.0),
            egui::RawInput::default(),
        );
        assert!(fresh_txt.contains("Last Vault sim: 2026-12-26 · Focus: m+"));
        assert!(fresh_txt.contains("Last Crest sim: 2026-12-26 · Focus: m+"));
        assert!(fresh_txt.contains("VAULT WINNER"));
        assert!(fresh_txt.contains("Fresh Mythic Band"));
        assert!(fresh_txt.contains("Head: Hero 1/6 -> Hero 2/6"));

        // Also exercise State 4 (install_in_progress latch).
        app.install_in_progress = true;
        let locked_txt = run_page_frame(
            &ctx,
            &mut app,
            vec2(1180.0, 720.0),
            egui::RawInput::default(),
        );
        assert!(locked_txt.contains("Update installation in progress"));
    }

    #[test]
    fn f4_manual_vault_draft_does_not_persist_until_parse_vault_commit() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_f4_vault_draft_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let store_path = engine_mgr::weekly_plan_store_path(&base);

        let mut state = WorkspaceState::default();
        state.app_data = base.clone();
        state.sim_ui.simc_text =
            "rogue=\"DraftTest\"\nlevel=90\nspec=subtlety\nhead=,id=101,ilevel=321\n".into();
        state.sim_ui.refresh_parsed_simc();
        let parsed = state
            .sim_ui
            .parsed_cache
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .clone();
        let key = state.weekly_plan_char_key().unwrap();

        let mut app = make_headless_app(state);

        // Typing a valid Vault line into manual_vault_draft MUST NOT mutate weekly_plan_store
        // or write weekly_plan.json on disk before Parse Vault is clicked!
        app.manual_vault_draft.insert(
            key.clone(),
            "# Draft Band (334)\n# finger1=,id=251020,bonus_id=12854\n".into(),
        );
        assert!(
            app.effective_vault_items(&parsed).is_empty(),
            "typing into draft buffer must not activate vault choices before Parse Vault"
        );
        assert!(
            !store_path.exists(),
            "typing into draft buffer must not write weekly_plan.json"
        );

        // Clicking Parse Vault commits to store and saves weekly_plan.json.
        let count = commit_manual_vault_draft(&mut app, &key);
        assert_eq!(count, 1);
        assert_eq!(app.effective_vault_items(&parsed).len(), 1);
        assert!(
            store_path.exists(),
            "Parse Vault must persist weekly_plan.json"
        );

        let (reloaded, warn) = engine_mgr::load_weekly_plan_store_at(&store_path);
        assert!(warn.is_none());
        assert!(
            reloaded.characters[&key]
                .manual_vault_text
                .contains("251020")
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
