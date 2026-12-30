//! The five pages: Overview, Upgrades, Farm Targets, Talents, Runs.
use crate::app::{App, Tab, cols, focus_delta, focus_tag, row_tag, ymd};
use crate::draw::*;
use crate::theme::body as bf;
use crate::theme::*;
use eframe::egui::{self, Align2, Rect, Stroke, StrokeKind, Ui, pos2, vec2};
use engine::items::SourceKind;
use engine::rank::{self, Focus, Origin, Report, Row, RunKind};
use engine::simc_json::Tag;
use engine::wow::{slot_group, slot_label};

const ROW_H: f32 = 50.0;
const HEAD_H: f32 = 48.0;
const COLS_H: f32 = 32.0;

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn focus_caption(rep: &Report, focus: Focus) -> String {
    match focus {
        Focus::Both => "Rank = mean of M+ and 1 Target gain".into(),
        _ => format!(
            "Rank = {} gain",
            focus_tag(rep, focus).map(|t| t.long()).unwrap_or("-")
        ),
    }
}

// ---------------------------------------------------------------- Overview

pub fn overview(app: &mut App, ui: &mut Ui, body: Rect) {
    let Some(g) = app.gear().cloned() else {
        no_gear(ui, body);
        return;
    };
    let tal = app.talents().cloned();
    let rep = &g.report;
    let shown_best = [
        rank::best_row(rep).and_then(|r| r.score).map(|s| s.pct),
        tal.as_deref()
            .and_then(|t| rank::best_talents(&t.report))
            .and_then(|r| r.score)
            .map(|s| s.pct),
    ]
    .into_iter()
    .flatten()
    .fold(f64::NEG_INFINITY, f64::max);

    // Surface any newer run on this character that tested a strictly larger real gain
    // so metadata-prioritized defaults never hide a newer, stronger result.
    let newer_better: Option<(String, String, f64, RunKind)> = app.cur().and_then(|ch| {
        ch.runs
            .iter()
            .filter(|r| {
                r.run.id != g.run.id
                    && Some(r.run.id.as_str()) != tal.as_deref().map(|t| t.run.id.as_str())
                    && r.run.modified > g.run.modified
            })
            .filter_map(|r| {
                let top = rank::best_row(&r.report)?;
                let pct = top.score?.pct;
                (pct > shown_best + 0.05)
                    .then(|| (r.run.id.clone(), ymd(r.run.modified), pct, r.report.kind))
            })
            .max_by(|a, b| a.2.total_cmp(&b.2))
    });

    let farms = app.farm_sources_for_gear();
    let hero = Rect::from_min_size(body.min, vec2(body.width(), 148.0));
    let mut copied_tal: Option<(String, String)> = None;
    let mut open_newer: Option<(String, RunKind)> = None;
    hero_card(
        ui,
        hero,
        &g,
        tal.as_deref(),
        newer_better.as_ref(),
        &farms,
        app.focus,
        &mut copied_tal,
        &mut open_newer,
    );
    if let Some((name, ts)) = copied_tal {
        ui.ctx().copy_text(ts);
        app.toast(ui, format!("Copied talent string: {name}"));
    }
    if let Some((run_id, kind)) = open_newer
        && let Some(ch_key) = app.cur().map(|c| c.key.clone())
    {
        app.select_run(ch_key, run_id, kind);
        return;
    }
    let mut lower_top = hero.bottom() + 16.0;
    let weights_info = rep
        .focus_scale_factors()
        .map(|(lbl, w)| (format!("{} · {} · {lbl}", g.run.id, ymd(g.run.modified)), w))
        .or_else(|| {
            app.cur()?
                .runs
                .iter()
                .filter(|r| !r.report.scale_factors.is_empty())
                .max_by_key(|r| r.run.modified)
                .and_then(|r| {
                    r.report.focus_scale_factors().map(|(lbl, w)| {
                        (format!("{} · {} · {lbl}", r.run.id, ymd(r.run.modified)), w)
                    })
                })
        });
    if let Some((stage_lbl, weights)) = weights_info {
        let sw_r = Rect::from_min_size(pos2(body.left(), lower_top), vec2(body.width(), 38.0));
        stat_weights_bar(ui, sw_r, &stage_lbl, &weights);
        lower_top = sw_r.bottom() + 14.0;
    }
    let farm_w = (body.width() * 0.32).clamp(280.0, 420.0);
    let table = Rect::from_min_max(
        pos2(body.left(), lower_top),
        pos2(body.right() - farm_w - 16.0, body.bottom()),
    );
    let farm_r = Rect::from_min_max(pos2(table.right() + 16.0, lower_top), body.right_bottom());
    let rows: Vec<usize> = (0..rep.rows.len()).collect();
    let table_note = format!(
        "{} · {} · {}",
        rep.run_id,
        ymd(g.run.modified),
        focus_caption(rep, app.focus)
    );
    gains_table(
        ui,
        table,
        rep,
        app.focus,
        &rows,
        "GAINS BY FIGHT STYLE",
        &table_note,
        false,
    );
    if let Some(target) = farm_next(ui, farm_r, &farms) {
        if let Some(name) = target {
            app.expanded = Some(name);
        }
        app.tab = Tab::Farm;
    }
}

fn stat_weights_bar(ui: &mut Ui, r: Rect, stage_label: &str, weights: &[(String, f64)]) {
    let p = ui.painter();
    p.rect_filled(r, 8.0, SURFACE);
    p.rect_stroke(r, 8.0, Stroke::new(1.0, BORDER), StrokeKind::Inside);
    let cy = r.center().y;
    let hx = r.left() + 16.0;
    let h_galley = p.layout_job(job("STAT WEIGHTS", display(12.0), INK, 1.4));
    let hw = h_galley.size().x;
    p.galley(pos2(hx, cy - h_galley.size().y / 2.0), h_galley, INK);

    let stage_r = text_at(
        p,
        pos2(r.right() - 16.0, cy),
        Align2::RIGHT_CENTER,
        stage_label,
        bf(12.0),
        INK2,
        240.0,
    );
    let summary = weights
        .iter()
        .map(|(k, v)| format!("{k} {v:.2}"))
        .collect::<Vec<_>>()
        .join("  ·  ");
    let vx = hx + hw + 18.0;
    let vw = (stage_r.left() - vx - 12.0).max(80.0);
    text_at(
        p,
        pos2(vx, cy),
        Align2::LEFT_CENTER,
        &summary,
        mono(13.0),
        INK,
        vw,
    );
}

/// Concise uppercase tile header label so every stage (including Dungeon Slice) fits at 1180px+.
fn tile_label(t: Tag) -> &'static str {
    match t {
        Tag::T1 => "1 TARGET",
        Tag::T2 => "2 TARGET",
        Tag::T3 => "3 TARGET",
        Tag::T5 => "5 TARGET",
        Tag::T8 => "8 TARGET",
        Tag::Route => "M+ ROUTE",
        Tag::Slice => "SLICE",
    }
}

fn no_gear(ui: &mut Ui, body: Rect) {
    let p = ui.painter();
    card(p, body);
    p.text(
        body.center(),
        Align2::CENTER_CENTER,
        "No gear sim for this character yet",
        display(20.0),
        INK,
    );
}

fn action_words(r: &Row) -> (String, String) {
    let slot = r.slot.as_deref().map(slot_label).unwrap_or_default();
    match r.origin {
        Origin::Owned => (
            "SWAP NOW · ALREADY IN YOUR BAGS".into(),
            format!("Equip {}", r.title),
        ),
        Origin::Drop | Origin::Catalyst | Origin::Tier => {
            let mut eyebrow = "FARM".to_string();
            if let Some(i) = &r.info {
                if let Some(inst) = &i.instance {
                    eyebrow.push_str(&format!(" · {}", inst.to_uppercase()));
                }
                if let Some(b) = &i.boss {
                    eyebrow.push_str(&format!(" · {}", b.to_uppercase()));
                }
            }
            if r.origin == Origin::Catalyst {
                eyebrow.push_str(" · CATALYST");
            }
            if r.origin == Origin::Tier {
                eyebrow = "TIER PIECE".into();
            }
            (eyebrow, format!("Get {}", r.title))
        }
        Origin::Upgrade => ("UPGRADE".into(), format!("Upgrade {}", r.title)),
        Origin::Combo => ("TRY THIS SET".into(), r.title.clone()),
        Origin::Talent => ("TALENT SWAP".into(), r.title.clone()),
        _ => (
            if slot.is_empty() {
                "TOP ACTION".into()
            } else {
                slot.to_uppercase()
            },
            r.title.clone(),
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn hero_card(
    ui: &mut Ui,
    r: Rect,
    gear_run: &crate::model::RunData,
    tal_run: Option<&crate::model::RunData>,
    newer_better: Option<&(String, String, f64, RunKind)>,
    farms: &[rank::FarmSource],
    focus: Focus,
    copied_tal: &mut Option<(String, String)>,
    open_newer: &mut Option<(String, RunKind)>,
) {
    let p = ui.painter().clone();
    let gear_rep = &gear_run.report;
    // Consider every real gain in the selected gear run (including combined gear+talent rows).
    let gear_top = rank::best_row(gear_rep);
    let tal_top = tal_run.and_then(|t| rank::best_talents(&t.report));
    let gear_pct = gear_top
        .and_then(|x| x.score)
        .map(|s| s.pct)
        .unwrap_or(f64::NEG_INFINITY);
    let tal_pct = tal_top
        .and_then(|x| x.score)
        .map(|s| s.pct)
        .unwrap_or(f64::NEG_INFINITY);
    enum HeroChoice<'a> {
        Talent {
            run: &'a crate::model::RunData,
            row: &'a Row,
        },
        Gear {
            row: &'a Row,
        },
    }

    let choice = match (tal_run.zip(tal_top), gear_top) {
        (Some((tr, trow)), _) if tal_pct > gear_pct => {
            Some(HeroChoice::Talent { run: tr, row: trow })
        }
        (_, Some(grow)) => Some(HeroChoice::Gear { row: grow }),
        _ => None,
    };

    if choice.is_some() {
        hot_card(&p, r);
    } else {
        card(&p, r);
    }
    let x = r.left() + 20.0;
    let active_rep = match &choice {
        Some(HeroChoice::Talent { run, .. }) => &run.report,
        _ => gear_rep,
    };
    let all_tiles = cols(active_rep);
    let compact = r.width() < 900.0;
    // On narrow viewports keep up to 3 tiles so hero copy has room; surface any hidden loss inline.
    let tiles: Vec<Tag> = if compact && all_tiles.len() > 3 {
        all_tiles
            .iter()
            .copied()
            .filter(|t| *t != Tag::T8)
            .collect()
    } else {
        all_tiles.clone()
    };
    let tile_w = if compact {
        124.0
    } else if tiles.len() >= 4 && r.width() < 1200.0 {
        128.0
    } else {
        146.0
    };
    let tiles_w = tiles.len() as f32 * (tile_w + 8.0);
    let text_w = (r.width() - 40.0 - tiles_w - 16.0).max(200.0);

    let Some(choice) = choice else {
        text_at(
            &p,
            pos2(x, r.top() + 22.0),
            Align2::LEFT_TOP,
            &format!(
                "NOTHING TO CHANGE · {} · {}",
                gear_rep.run_id.to_uppercase(),
                ymd(gear_run.run.modified)
            ),
            display(12.0),
            INK2,
            text_w,
        );
        text_at(
            &p,
            pos2(x, r.top() + 48.0),
            Align2::LEFT_TOP,
            "No tested change beats your current setup",
            display(24.0),
            INK,
            text_w,
        );
        let n = gear_rep.rows.len();
        let noise = gear_rep.rows.iter().filter(|x| x.noise()).count();
        paragraph(
            &p,
            pos2(x, r.top() + 88.0),
            text_w,
            &[(
                &format!(
                    "{n} changes tested in run {} ({}). {noise} are within noise; the rest lose DPS.",
                    gear_rep.run_id,
                    ymd(gear_run.run.modified)
                ),
                bf(14.0),
                INK2,
            )],
        );
        return;
    };

    let b = badge(&p, pos2(x, r.top() + 18.0), "#1 ACTION");
    let eyebrow_font = display(12.0);
    let eyebrow_spacing = if compact { 0.5 } else { 1.0 };
    let hero_row: &Row = match choice {
        HeroChoice::Talent { run: tr, row } => {
            let eyebrow = if compact {
                format!(
                    "TALENTS · {} · {}",
                    tr.run.id.to_uppercase(),
                    ymd(tr.run.modified)
                )
            } else {
                format!(
                    "TALENT SWAP · {} · {}",
                    tr.run.id.to_uppercase(),
                    ymd(tr.run.modified)
                )
            };
            let ey_g = {
                let mut j = job(&eyebrow, eyebrow_font, BRONZE, eyebrow_spacing);
                j.wrap.max_width = (text_w - b.width() - 10.0).max(60.0);
                j.wrap.break_anywhere = true;
                j.wrap.overflow_character = Some('…');
                p.layout_job(j)
            };
            p.galley(
                pos2(b.right() + 10.0, b.center().y - ey_g.size().y / 2.0),
                ey_g,
                BRONZE,
            );
            let title = format!("Switch to {}", row.title);
            let copy_reserve = if row.talents.is_some() { 108.0 } else { 0.0 };
            let title_r = text_at(
                &p,
                pos2(x, r.top() + 50.0),
                Align2::LEFT_TOP,
                &title,
                display(if compact { 20.0 } else { 22.0 }),
                INK,
                (text_w - copy_reserve).max(140.0),
            );
            if let Some(ts) = &row.talents {
                let bx = (title_r.right() + 12.0).min(x + text_w - 96.0);
                let br = Rect::from_min_size(pos2(bx, title_r.center().y - 13.0), vec2(96.0, 26.0));
                if draw_hero_copy_build_btn(ui, &p, br, "Copy recommended talent import string") {
                    *copied_tal = Some((row.title.clone(), ts.clone()));
                }
            }
            // Detail line: clearly separate the talent sim from the gear run (never add gains).
            let mut parts: Vec<(String, egui::FontId, egui::Color32)> = Vec::new();
            if let Some(gr) = gear_top {
                let (_, gtitle) = action_words(gr);
                let gpct = gr.score.map(|s| gain_text(s.pct)).unwrap_or_default();
                parts.push((
                    format!(
                        "Gear run ({} · {}): ",
                        gear_run.run.id,
                        ymd(gear_run.run.modified)
                    ),
                    bf(13.0),
                    INK2,
                ));
                parts.push((gtitle, semi(13.0), INK));
                if !gpct.is_empty() {
                    parts.push((format!(" ({gpct})."), monob(13.0), WIN));
                }
            } else {
                parts.push((
                    format!(
                        "Free in-game loadout switch from {} ({}).",
                        tr.run.id,
                        ymd(tr.run.modified)
                    ),
                    bf(13.0),
                    INK2,
                ));
            }
            let refs: Vec<(&str, egui::FontId, egui::Color32)> = parts
                .iter()
                .map(|(a, b, c)| (a.as_str(), b.clone(), *c))
                .collect();
            let dh = paragraph(&p, pos2(x, r.top() + 88.0), text_w, &refs);
            if let Some((nid, ndate, npct, nkind)) = newer_better {
                let prefix = if ndate == &ymd(gear_run.run.modified) {
                    "Other run"
                } else {
                    "Newer run"
                };
                let link_txt = format!(
                    "{prefix} {nid} ({ndate}) tested {} — Open →",
                    gain_text(*npct)
                );
                let ly = (r.top() + 92.0 + dh).min(r.bottom() - 22.0);
                let lr = text_at(
                    &p,
                    pos2(x, ly),
                    Align2::LEFT_TOP,
                    &link_txt,
                    semi(12.0),
                    INFO,
                    text_w,
                );
                let lresp = ui
                    .interact(
                        lr.expand2(vec2(2.0, 2.0)),
                        ui.scope_id().with("hero-open-newer"),
                        egui::Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("Switch to this newer run (separate baseline, not summed)");
                if lresp.has_focus() {
                    focus_ring(&p, lr, 2.0);
                }
                if lresp.clicked() {
                    *open_newer = Some((nid.clone(), *nkind));
                }
            }
            row
        }
        HeroChoice::Gear { row } => {
            let (eyebrow_base, title) = action_words(row);
            let eyebrow = format!(
                "{eyebrow_base} · {} · {}",
                gear_run.run.id.to_uppercase(),
                ymd(gear_run.run.modified)
            );
            let ey_g = {
                let mut j = job(&eyebrow, eyebrow_font, BRONZE, eyebrow_spacing);
                j.wrap.max_width = (text_w - b.width() - 10.0).max(60.0);
                j.wrap.break_anywhere = true;
                j.wrap.overflow_character = Some('…');
                p.layout_job(j)
            };
            p.galley(
                pos2(b.right() + 10.0, b.center().y - ey_g.size().y / 2.0),
                ey_g,
                BRONZE,
            );
            let copy_reserve = if row.talents.is_some() { 108.0 } else { 0.0 };
            let title_r = text_at(
                &p,
                pos2(x, r.top() + 50.0),
                Align2::LEFT_TOP,
                &title,
                display(if compact { 20.0 } else { 22.0 }),
                INK,
                (text_w - copy_reserve).max(140.0),
            );
            if let Some(ts) = &row.talents {
                let bx = (title_r.right() + 12.0).min(x + text_w - 96.0);
                let br = Rect::from_min_size(pos2(bx, title_r.center().y - 13.0), vec2(96.0, 26.0));
                if draw_hero_copy_build_btn(ui, &p, br, "Copy talent import string from this row") {
                    *copied_tal = Some((row.title.clone(), ts.clone()));
                }
            }
            // Detail sentence: slot and what it replaces, then next farm or hidden-stage loss note.
            let mut parts: Vec<(String, egui::FontId, egui::Color32)> = Vec::new();
            let mut first = String::new();
            if let Some(s) = &row.slot {
                first.push_str(&slot_label(s));
                if let Some(rep_name) = &row.replaces
                    && rep_name != &row.title
                {
                    first.push_str(&format!(", replacing {rep_name}"));
                }
                first.push_str(". ");
            } else if !row.subtitle.is_empty() {
                first.push_str(&format!("{}. ", row.subtitle));
            }
            parts.push((first, bf(14.0), INK2));
            // Surface any real loss on a simmed stage not shown in the compact tile set (e.g., 8T).
            let hidden_losses: Vec<String> = row
                .deltas
                .iter()
                .filter(|(t, d)| !tiles.contains(t) && !d.noise() && d.pct < 0.0)
                .map(|(t, d)| format!("{} {}", t.short(), gain_text(d.pct)))
                .collect();
            if !hidden_losses.is_empty() {
                parts.push((
                    format!("Loss on {}. ", hidden_losses.join(", ")),
                    semi(13.0),
                    LOSS,
                ));
            } else if let (Some(tr), Some(trow)) = (tal_run, tal_top)
                && let Some(ts) = trow.score
            {
                parts.push((
                    format!(
                        "Separate talent run ({} · {}): ",
                        tr.run.id,
                        ymd(tr.run.modified)
                    ),
                    bf(13.0),
                    INK2,
                ));
                parts.push((format!("Switch to {}", trow.title), semi(13.0), INK));
                parts.push((format!(" ({}).", gain_text(ts.pct)), monob(13.0), WIN));
            } else {
                let next = farms.iter().find(|f| {
                    f.upgrades > 0
                        && Some(&f.name) != row.info.as_ref().and_then(|i| i.instance.as_ref())
                });
                if let Some(f) = next {
                    parts.push(("Then farm ".into(), bf(14.0), INK2));
                    parts.push((f.name.clone(), semi(14.0), INK));
                    parts.push((
                        format!(
                            ": {} upgrade{}, best {}.",
                            f.upgrades,
                            if f.upgrades == 1 { "" } else { "s" },
                            gain_text(f.best)
                        ),
                        bf(14.0),
                        INK2,
                    ));
                }
            }
            let refs: Vec<(&str, egui::FontId, egui::Color32)> = parts
                .iter()
                .map(|(a, b, c)| (a.as_str(), b.clone(), *c))
                .collect();
            let dh = paragraph(&p, pos2(x, r.top() + 88.0), text_w, &refs);
            if let Some((nid, ndate, npct, nkind)) = newer_better {
                let prefix = if ndate == &ymd(gear_run.run.modified) {
                    "Other run"
                } else {
                    "Newer run"
                };
                let link_txt = format!(
                    "{prefix} {nid} ({ndate}) tested {} — Open →",
                    gain_text(*npct)
                );
                let ly = (r.top() + 92.0 + dh).min(r.bottom() - 22.0);
                let lr = text_at(
                    &p,
                    pos2(x, ly),
                    Align2::LEFT_TOP,
                    &link_txt,
                    semi(12.0),
                    INFO,
                    text_w,
                );
                let lresp = ui
                    .interact(
                        lr.expand2(vec2(2.0, 2.0)),
                        ui.scope_id().with("hero-open-newer"),
                        egui::Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("Switch to this newer run (separate baseline, not summed)");
                if lresp.has_focus() {
                    focus_ring(&p, lr, 2.0);
                }
                if lresp.clicked() {
                    *open_newer = Some((nid.clone(), *nkind));
                }
            }
            row
        }
    };

    // Fight-style tiles (concise labels so label and ±err never clip or collide at 1180x720+).
    let ftag = focus_tag(active_rep, focus);
    let mut tx = r.right() - 20.0 - tiles_w + 8.0;
    let axis = Axis::fit(hero_row.deltas.values().map(|d| (d.pct, d.err)));
    let tight_tile = tile_w < 134.0;
    for t in tiles {
        let tr = Rect::from_min_size(pos2(tx, r.top() + 30.0), vec2(tile_w, 82.0));
        let hot = Some(t) == ftag && focus != Focus::Both;
        p.rect_filled(tr, 8.0, if hot { ORANGE_BG } else { WELL });
        p.rect_stroke(
            tr,
            8.0,
            Stroke::new(1.0, if hot { ORANGE } else { BORDER }),
            StrokeKind::Inside,
        );
        let tile_pad = 9.0;
        let err_r = hero_row.deltas.get(&t).map(|d| {
            text_at(
                &p,
                pos2(tr.right() - tile_pad, tr.top() + 15.0),
                Align2::RIGHT_CENTER,
                &format!("±{:.2}", d.err),
                mono(12.0),
                MUTED,
                52.0,
            )
        });
        let lbl_max_w = err_r
            .map(|er| (er.left() - (tr.left() + tile_pad) - 4.0).max(36.0))
            .unwrap_or(tile_w - 2.0 * tile_pad);
        let mut lbl_job = job(
            tile_label(t),
            semi(12.0),
            MUTED,
            if tight_tile { 0.0 } else { 0.4 },
        );
        lbl_job.wrap.max_width = lbl_max_w;
        lbl_job.wrap.break_anywhere = true;
        lbl_job.wrap.overflow_character = Some('…');
        let lbl_g = p.layout_job(lbl_job);
        p.galley(
            pos2(tr.left() + tile_pad, tr.top() + 15.0 - lbl_g.size().y / 2.0),
            lbl_g,
            MUTED,
        );

        if let Some(d) = hero_row.deltas.get(&t) {
            text_at(
                &p,
                pos2(tr.left() + tile_pad, tr.top() + 41.0),
                Align2::LEFT_CENTER,
                &gain_text(d.pct),
                monob(if tight_tile { 20.0 } else { 22.0 }),
                gain_color(d.pct, d.noise()),
                tile_w - 2.0 * tile_pad,
            );
            let wr = Rect::from_min_size(
                pos2(tr.left() + tile_pad, tr.top() + 60.0),
                vec2(tile_w - 2.0 * tile_pad, 16.0),
            );
            let c = if hot {
                ORANGE
            } else {
                gain_color(d.pct, d.noise())
            };
            whisker(&p, wr, axis, d.pct, d.err, c, d.noise());
        } else {
            text_at(
                &p,
                pos2(tr.left() + 9.0, tr.top() + 41.0),
                Align2::LEFT_CENTER,
                "not simmed",
                bf(13.0),
                MUTED,
                tile_w - 18.0,
            );
        }
        tx += tile_w + 8.0;
    }
}

/// Ranked table with a value column per fight style. `whiskers_all` draws a shared-scale whisker
/// per style on wide Upgrades viewports (>= 1320px); otherwise one whisker matching the active focus.
#[allow(clippy::too_many_arguments)]
fn gains_table(
    ui: &mut Ui,
    r: Rect,
    rep: &Report,
    focus: Focus,
    rows: &[usize],
    title: &str,
    note: &str,
    whiskers_all: bool,
) {
    let p = ui.painter().clone();
    card(&p, r);
    heading(&p, pos2(r.left() + 16.0, r.top() + 17.0), title, INK);
    text_at(
        &p,
        pos2(r.right() - 16.0, r.top() + 24.0),
        Align2::RIGHT_CENTER,
        note,
        bf(13.0),
        INK2,
        r.width() * 0.55,
    );
    hline(&p, r.left(), r.right(), r.top() + HEAD_H);
    let tags = cols(rep);
    let ftag = focus_tag(rep, focus);
    // Only expand to per-style whiskers when there is generous horizontal room (wide Upgrades).
    let multi_wh = whiskers_all && r.width() >= 1320.0;
    let show_single_wh = !multi_wh && r.width() >= 700.0;
    // Identical 10px side padding across header and all rows inside the 10px card gutter.
    let row_inset = 10.0;
    let row_pad = 10.0;
    let item_x = r.left() + row_inset + row_pad;
    let right_edge = r.right() - row_inset - row_pad;
    let pill_w = 96.0;
    let val_w = if r.width() < 640.0 { 56.0 } else { 64.0 };
    let wh_w = if multi_wh {
        136.0
    } else {
        (r.width() * 0.16).clamp(112.0, 200.0)
    };

    let mut x = right_edge - pill_w - 10.0;
    let single_wh_rect: Option<(f32, f32)> = if show_single_wh {
        let wl = x - wh_w;
        x = wl - 24.0;
        Some((wl, wl + wh_w))
    } else {
        None
    };

    // Lay out value columns (+ per-style whiskers when in wide multi-whisker mode) right-to-left.
    let mut specs = Vec::new();
    for t in tags.iter().rev() {
        let wl = if multi_wh { x - wh_w } else { x };
        let vr = if multi_wh { wl - 20.0 } else { wl };
        specs.push((*t, vr, multi_wh.then_some((wl, x))));
        x = vr - val_w;
    }
    let item_w = (x - item_x - 8.0).max(120.0);
    let y_head = r.top() + HEAD_H + COLS_H / 2.0;

    // One shared axis across all styles in multi-whisker mode so equal distances mean equal gains;
    // in single-whisker mode, fit the exact focus delta (which plots row.score in Focus::Both).
    let shared_axis = if multi_wh {
        Axis::fit(rows.iter().flat_map(|&i| {
            tags.iter()
                .filter_map(move |t| rep.rows[i].deltas.get(t).map(|d| (d.pct, d.err)))
        }))
    } else {
        Axis::fit(
            rows.iter()
                .filter_map(|&i| focus_delta(&rep.rows[i], rep, focus).map(|d| (d.pct, d.err))),
        )
    };

    let mut colx: Vec<(Tag, f32, Option<Rect>)> = Vec::new();
    caption(&p, pos2(item_x, y_head), Align2::LEFT_CENTER, "ITEM");
    for (t, vr, wh) in &specs {
        let is_sort_col = Some(*t) == ftag && focus != Focus::Both;
        if is_sort_col {
            let lbl = format!("{} ▾", t.short());
            let g = p.layout_job(job(&lbl, semi(12.0), BRONZE, 0.8));
            let hr = Align2::RIGHT_CENTER.anchor_size(pos2(*vr, y_head), g.size());
            p.galley(hr.min, g, BRONZE);
        } else {
            caption(&p, pos2(*vr, y_head), Align2::RIGHT_CENTER, t.short());
        }
        if let Some((a, b)) = wh {
            let wr = Rect::from_min_max(pos2(*a, y_head - 8.0), pos2(*b, y_head + 8.0));
            whisker_ticks(&p, wr, shared_axis, y_head);
        }
        colx.push((
            *t,
            *vr,
            wh.map(|(a, b)| Rect::from_min_max(pos2(a, 0.0), pos2(b, 0.0))),
        ));
    }
    if let Some((a, b)) = single_wh_rect {
        let wr = Rect::from_min_max(pos2(a, y_head - 8.0), pos2(b, y_head + 8.0));
        whisker_ticks(&p, wr, shared_axis, y_head);
    }
    caption(&p, pos2(right_edge, y_head), Align2::RIGHT_CENTER, "SOURCE");
    hline(&p, r.left(), r.right(), r.top() + HEAD_H + COLS_H);
    let list = Rect::from_min_max(
        pos2(r.left() + 1.0, r.top() + HEAD_H + COLS_H + 1.0),
        pos2(r.right() - 1.0, r.bottom() - 8.0),
    );
    let top_name = rank::best_row(rep).map(|x| x.name.clone());
    at(ui, list, |ui| {
        egui::ScrollArea::vertical()
            .id_salt(("gains", title))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                let row_w = ui.available_width().max(200.0);
                if rows.is_empty() {
                    let (rr, _) = ui.allocate_exact_size(vec2(row_w, ROW_H), egui::Sense::hover());
                    text_at(
                        ui.painter(),
                        pos2(item_x, rr.center().y),
                        Align2::LEFT_CENTER,
                        "No items match the filters.",
                        bf(14.0),
                        INK2,
                        row_w,
                    );
                }
                for &i in rows {
                    let row = &rep.rows[i];
                    let (rr, _) = ui.allocate_exact_size(vec2(row_w, ROW_H), egui::Sense::hover());
                    if !ui.is_rect_visible(rr) {
                        continue;
                    }
                    let resp = row_hover(ui, rr, ("g", title, i));
                    let p = ui.painter().clone();
                    let is_top = top_name.as_deref() == Some(&row.name);
                    if is_top {
                        // Non-shifting #1 highlight card with 3px overlay orange left bar.
                        let hi = Rect::from_min_max(
                            pos2(r.left() + row_inset, rr.top() + 2.0),
                            pos2(r.right() - row_inset, rr.bottom() - 2.0),
                        );
                        p.rect_filled(hi, 6.0, ORANGE_BG);
                        p.rect_filled(
                            Rect::from_min_size(hi.min, vec2(3.0, hi.height())),
                            egui::CornerRadius {
                                nw: 6,
                                sw: 6,
                                ne: 0,
                                se: 0,
                            },
                            ORANGE,
                        );
                    }
                    let noise = row.noise();
                    let (tc, sc) = if noise { (MUTED, MUTED) } else { (INK, INK2) };
                    text_at(
                        &p,
                        pos2(item_x, rr.top() + 16.0),
                        Align2::LEFT_CENTER,
                        &row.title,
                        semi(14.0),
                        tc,
                        item_w,
                    );
                    text_at(
                        &p,
                        pos2(item_x, rr.top() + 34.0),
                        Align2::LEFT_CENTER,
                        &row.subtitle,
                        bf(12.0),
                        sc,
                        item_w,
                    );
                    let cy = rr.center().y;
                    for (t, vr, wh) in &colx {
                        if let Some(d) = row.deltas.get(t) {
                            let dn = d.noise();
                            text_at(
                                &p,
                                pos2(*vr, cy),
                                Align2::RIGHT_CENTER,
                                &gain_text(d.pct),
                                monob(13.0),
                                gain_color(d.pct, dn || noise),
                                val_w,
                            );
                            if let Some(w) = wh {
                                let wr = Rect::from_min_max(
                                    pos2(w.left(), cy - 8.0),
                                    pos2(w.right(), cy + 8.0),
                                );
                                let c = if is_top && Some(*t) == ftag && focus != Focus::Both {
                                    ORANGE
                                } else {
                                    gain_color(d.pct, dn)
                                };
                                whisker(&p, wr, shared_axis, d.pct, d.err, c, dn);
                            }
                        } else {
                            text_at(
                                &p,
                                pos2(*vr, cy),
                                Align2::RIGHT_CENTER,
                                "–",
                                mono(13.0),
                                MUTED,
                                val_w,
                            );
                        }
                    }
                    if let Some((a, b)) = single_wh_rect
                        && let Some(d) = focus_delta(row, rep, focus)
                    {
                        let dn = d.noise();
                        let wr = Rect::from_min_max(pos2(a, cy - 8.0), pos2(b, cy + 8.0));
                        let c = if is_top {
                            ORANGE
                        } else {
                            gain_color(d.pct, dn)
                        };
                        whisker(&p, wr, shared_axis, d.pct, d.err, c, dn);
                    }
                    let (txt, col, dashed) = row_tag(row);
                    pill(
                        &p,
                        pos2(right_edge, cy),
                        Align2::RIGHT_CENTER,
                        txt,
                        col,
                        dashed,
                    );
                    if !is_top {
                        hline(&p, r.left() + row_inset, r.right() - row_inset, rr.bottom());
                    }
                    resp.on_hover_ui(|ui| row_tooltip(ui, row));
                }
                ui.add_space(6.0);
            });
    });
}

fn row_tooltip(ui: &mut Ui, row: &Row) {
    ui.label(egui::RichText::new(&row.title).strong());
    ui.label(
        egui::RichText::new(format!("Profileset {}", row.name))
            .small()
            .color(INK2),
    );
    for d in &row.deltas {
        ui.label(
            egui::RichText::new(format!(
                "{:<14} {} ±{:.2}%  ({:+.0} DPS)",
                d.0.long(),
                gain_text(d.1.pct),
                d.1.err,
                d.1.dps
            ))
            .monospace(),
        );
    }
    for it in &row.items {
        let mut s = format!("{}: item {}", it.slot, it.id);
        if let Some(l) = it.ilevel {
            s.push_str(&format!(" ilvl {l}"));
        }
        ui.label(egui::RichText::new(s).small().color(INK2));
    }
    if !row.mapped {
        ui.label(
            egui::RichText::new(
                "No gear or talent overrides found in JSON or companion .simc; name shown as simmed.",
            )
            .small()
            .color(GOLD),
        );
    }
}

/// Subtle ember bordered CTA for the Overview hero so KeystoneLoot's `COPY STRING` remains
/// the sole solid `#FF6A00` CTA on Overview (F14).
fn draw_hero_copy_build_btn(ui: &mut Ui, p: &egui::Painter, br: Rect, tooltip: &str) -> bool {
    let resp = ui
        .interact(
            br,
            ui.scope_id().with("hero-copy-tal"),
            egui::Sense::click(),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip);
    let fill = if resp.hovered() {
        SURFACE_HI
    } else {
        ORANGE_BG
    };
    let border = if resp.hovered() { ORANGE_HI } else { BRONZE };
    let fg = if resp.hovered() {
        ORANGE_HI
    } else {
        ORANGE_TEXT
    };
    p.rect_filled(br, 4.0, fill);
    p.rect_stroke(br, 4.0, Stroke::new(1.0, border), StrokeKind::Inside);
    if resp.has_focus() {
        focus_ring(p, br, 4.0);
    }
    p.text(
        br.center(),
        Align2::CENTER_CENTER,
        "COPY BUILD",
        monob(12.0),
        fg,
    );
    resp.clicked()
}

fn farm_max_best(farms: &[rank::FarmSource]) -> f64 {
    farms
        .iter()
        .filter(|f| f.upgrades > 0 && f.best.is_finite() && f.best > 0.0)
        .map(|f| f.best)
        .fold(0.0_f64, f64::max)
}

fn farm_bar_width(gain: f64, max_gain: f64, track_width: f32) -> f32 {
    if !gain.is_finite()
        || !max_gain.is_finite()
        || gain <= 0.0
        || max_gain <= 0.0
        || track_width <= 0.0
    {
        return 0.0;
    }
    let ratio = (gain / max_gain).clamp(0.0, 1.0);
    (track_width as f64 * ratio) as f32
}

/// Farm Next list on the overview. Returns `Some(Some(source_name))` when a source is clicked,
/// or `Some(None)` when the "+N more on Farm Targets" footer is clicked.
fn farm_next(ui: &mut Ui, r: Rect, farms: &[rank::FarmSource]) -> Option<Option<String>> {
    let p = ui.painter().clone();
    card(&p, r);
    heading(&p, pos2(r.left() + 16.0, r.top() + 17.0), "FARM NEXT", INK);
    text_at(
        &p,
        pos2(r.right() - 16.0, r.top() + 24.0),
        Align2::RIGHT_CENTER,
        "by best gain",
        bf(13.0),
        INK2,
        140.0,
    );
    hline(&p, r.left(), r.right(), r.top() + HEAD_H);
    let mut y = r.top() + HEAD_H;
    let max_best = farm_max_best(farms);
    let mut clicked: Option<Option<String>> = None;
    if farms.is_empty() {
        paragraph(
            &p,
            pos2(r.left() + 16.0, y + 16.0),
            r.width() - 32.0,
            &[(
                "This run has no drops with a known source. A drop scan (every dungeon, raid and Delve item per slot) fills this list.",
                bf(13.0),
                INK2,
            )],
        );
        return None;
    }
    let footer_h = 34.0;
    for (n, f) in farms.iter().enumerate() {
        let h = 70.0;
        let has_more_after = n + 1 < farms.len();
        let reserve = if has_more_after { footer_h } else { 4.0 };
        if y + h + reserve > r.bottom() {
            let more = farms.len() - n;
            let fr = Rect::from_min_max(
                pos2(r.left() + 1.0, y),
                pos2(r.right() - 1.0, (y + footer_h).min(r.bottom() - 1.0)),
            );
            let fresp =
                row_click(ui, fr, "farm-more").on_hover_cursor(egui::CursorIcon::PointingHand);
            text_at(
                &p,
                pos2(r.left() + 16.0, fr.center().y),
                Align2::LEFT_CENTER,
                &format!("+{more} more on Farm Targets →"),
                semi(13.0),
                if fresp.hovered() { ORANGE_HI } else { INK2 },
                r.width() - 32.0,
            );
            if fresp.clicked() {
                clicked = Some(None);
            }
            break;
        }
        let rr = Rect::from_min_size(pos2(r.left() + 1.0, y), vec2(r.width() - 2.0, h));
        let resp = row_click(ui, rr, ("farm", n)).on_hover_cursor(egui::CursorIcon::PointingHand);
        let dim = f.upgrades == 0;
        let x = r.left() + 16.0;
        text_at(
            &p,
            pos2(x, y + 22.0),
            Align2::LEFT_CENTER,
            &format!("{}", n + 1),
            mono(13.0),
            MUTED,
            20.0,
        );
        let nx = x + 32.0;
        let right = r.right() - 16.0;
        let gtxt = if dim {
            "–".to_string()
        } else {
            gain_text(f.best)
        };
        let gr = text_at(
            &p,
            pos2(right, y + 22.0),
            Align2::RIGHT_CENTER,
            &gtxt,
            monob(14.0),
            if dim { MUTED } else { WIN },
            90.0,
        );
        text_at(
            &p,
            pos2(nx, y + 22.0),
            Align2::LEFT_CENTER,
            &f.name,
            semi(14.0),
            if dim { MUTED } else { INK },
            gr.left() - nx - 8.0,
        );
        let compact_farm = r.width() < 292.0;
        let kind = match f.kind {
            SourceKind::Dungeon => {
                if compact_farm {
                    "M+"
                } else {
                    "M+ dungeon"
                }
            }
            SourceKind::Raid => "Raid",
            SourceKind::Delves => "Delves",
            k => k.label(),
        };
        let sub = if dim {
            format!("{kind} · 0 upgrades · {} within noise", f.noise)
        } else if compact_farm {
            format!("{kind} · {} upg · sum {}", f.upgrades, gain_text(f.sum))
        } else {
            format!(
                "{kind} · {} upgrade{} · sum {}",
                f.upgrades,
                if f.upgrades == 1 { "" } else { "s" },
                gain_text(f.sum)
            )
        };
        text_at(
            &p,
            pos2(nx, y + 42.0),
            Align2::LEFT_CENTER,
            &sub,
            bf(12.0),
            if dim { MUTED } else { INK2 },
            right - nx,
        );
        let bar = Rect::from_min_size(pos2(nx, y + 56.0), vec2(right - nx, 4.0));
        p.rect_filled(bar, 2.0, WELL);
        if !dim && f.best > 0.0 {
            let w = farm_bar_width(f.best, max_best, bar.width());
            if w > 0.0 {
                p.rect_filled(Rect::from_min_size(bar.min, vec2(w, 4.0)), 2.0, WIN);
            }
        }
        hline(&p, rr.left(), rr.right(), rr.bottom());
        if resp.clicked() {
            clicked = Some(Some(f.name.clone()));
        }
        y += h;
    }
    clicked
}

// ---------------------------------------------------------------- Upgrades

const SOURCES: [&str; 7] = ["All", "M+", "Raid", "Delves", "Tier", "Owned", "Other"];

fn source_match(r: &Row, f: &str) -> bool {
    let kind = r.info.as_ref().map(|i| i.kind);
    match f {
        "M+" => kind == Some(SourceKind::Dungeon) && r.origin != Origin::Owned,
        "Raid" => kind == Some(SourceKind::Raid) && r.origin != Origin::Owned,
        "Delves" => kind == Some(SourceKind::Delves) && r.origin != Origin::Owned,
        "Tier" => r.origin == Origin::Tier,
        "Owned" => r.origin == Origin::Owned,
        "Other" => matches!(
            r.origin,
            Origin::Combo | Origin::Other | Origin::Upgrade | Origin::Talent
        ),
        _ => true,
    }
}

pub fn upgrades(app: &mut App, ui: &mut Ui, body: Rect) {
    let Some(g) = app.gear().cloned() else {
        no_gear(ui, body);
        return;
    };
    let rep = &g.report;
    let p = ui.painter().clone();
    // Filter bar.
    let mut groups: Vec<String> = Vec::new();
    for r in &rep.rows {
        if let Some(s) = &r.slot {
            let gname = slot_group(s).to_string();
            if !groups.contains(&gname) {
                groups.push(gname);
            }
        }
    }
    let y = body.top() + 4.0;
    let mut slot_items: Vec<String> = vec!["All".into()];
    slot_items.extend(groups.iter().map(|s| slot_label(s)));
    let slot_on = app
        .slot_filter
        .as_ref()
        .and_then(|s| groups.iter().position(|g| g == s).map(|i| i + 1))
        .unwrap_or(0);
    let refs: Vec<&str> = slot_items.iter().map(|s| s.as_str()).collect();
    let slot_lbl_w = p.layout_no_wrap("SLOT".into(), semi(12.0), INK2).size().x;
    let src_lbl_w = p.layout_no_wrap("SOURCE".into(), semi(12.0), INK2).size().x;
    let slot_nat_w = segmented_width(&p, &refs);
    let src_nat_w = segmented_width(&p, &SOURCES);
    let single_row_w = slot_lbl_w + 10.0 + slot_nat_w + 20.0 + src_lbl_w + 10.0 + src_nat_w;
    let stacked = single_row_w > body.width();

    let src_on = app
        .source_filter
        .and_then(|s| SOURCES.iter().position(|x| *x == s))
        .unwrap_or(0);

    let table_top = if !stacked {
        let mut x = body.left();
        let l = text_at(
            &p,
            pos2(x, y + 14.0),
            Align2::LEFT_CENTER,
            "SLOT",
            semi(12.0),
            INK2,
            60.0,
        );
        x = l.right() + 10.0;
        let sr = Rect::from_min_size(pos2(x, y), vec2(slot_nat_w, 28.0));
        if let Some(i) = segmented(ui, sr, &refs, slot_on, "slots") {
            app.slot_filter = (i > 0).then(|| groups[i - 1].clone());
        }
        x = sr.right() + 20.0;
        let l = text_at(
            &p,
            pos2(x, y + 14.0),
            Align2::LEFT_CENTER,
            "SOURCE",
            semi(12.0),
            INK2,
            70.0,
        );
        x = l.right() + 10.0;
        let srr = Rect::from_min_size(pos2(x, y), vec2(src_nat_w.min(body.right() - x), 28.0));
        if let Some(i) = segmented(ui, srr, &SOURCES, src_on, "sources") {
            app.source_filter = (i > 0).then_some(SOURCES[i]);
        }
        body.top() + 46.0
    } else {
        // Two clean uncompressed rows so filter labels never collide on narrow viewports.
        let label_col = src_lbl_w.max(slot_lbl_w) + 10.0;
        text_at(
            &p,
            pos2(body.left(), y + 14.0),
            Align2::LEFT_CENTER,
            "SLOT",
            semi(12.0),
            INK2,
            60.0,
        );
        let max_row_w = (body.width() - label_col).max(200.0);
        let sr = Rect::from_min_size(
            pos2(body.left() + label_col, y),
            vec2(slot_nat_w.min(max_row_w), 28.0),
        );
        if let Some(i) = segmented(ui, sr, &refs, slot_on, "slots") {
            app.slot_filter = (i > 0).then(|| groups[i - 1].clone());
        }
        let y2 = y + 34.0;
        text_at(
            &p,
            pos2(body.left(), y2 + 14.0),
            Align2::LEFT_CENTER,
            "SOURCE",
            semi(12.0),
            INK2,
            70.0,
        );
        let srr = Rect::from_min_size(
            pos2(body.left() + label_col, y2),
            vec2(src_nat_w.min(max_row_w), 28.0),
        );
        if let Some(i) = segmented(ui, srr, &SOURCES, src_on, "sources") {
            app.source_filter = (i > 0).then_some(SOURCES[i]);
        }
        body.top() + 80.0
    };
    let rows: Vec<usize> = rep
        .rows
        .iter()
        .enumerate()
        .filter(|(_, r)| {
            app.slot_filter
                .as_ref()
                .is_none_or(|s| r.slot.as_deref().map(slot_group) == Some(s.as_str()))
        })
        .filter(|(_, r)| app.source_filter.is_none_or(|f| source_match(r, f)))
        .map(|(i, _)| i)
        .collect();
    let ups = rows.iter().filter(|&&i| rep.rows[i].real_gain()).count();
    let noise = rows.iter().filter(|&&i| rep.rows[i].noise()).count();
    let loss = rows.len() - ups - noise;
    let summary = format!(
        "{} items · {ups} upgrades · {noise} within noise · {loss} loss",
        rows.len()
    );
    let table = Rect::from_min_max(pos2(body.left(), table_top), body.right_bottom());
    gains_table(
        ui,
        table,
        rep,
        app.focus,
        &rows,
        "RANKED UPGRADES",
        &summary,
        true,
    );
}

// ---------------------------------------------------------------- Farm Targets

pub fn farm(app: &mut App, ui: &mut Ui, body: Rect) {
    let Some(g) = app.gear().cloned() else {
        no_gear(ui, body);
        return;
    };
    let rep = &g.report;
    let farms = app.farm_sources_for_gear();
    if farms.is_empty() {
        let p = ui.painter();
        card(p, body);
        p.text(
            body.center() - vec2(0.0, 10.0),
            Align2::CENTER_CENTER,
            "No drops in this run",
            display(20.0),
            INK,
        );
        p.text(
            body.center() + vec2(0.0, 18.0),
            Align2::CENTER_CENTER,
            "Pick a drop scan on the Runs page, or sim one.",
            bf(14.0),
            INK2,
        );
        return;
    }
    let open = app
        .expanded
        .clone()
        .filter(|n| farms.iter().any(|f| &f.name == n))
        .unwrap_or_else(|| farms[0].name.clone());
    let ids = app.target_ids();
    let tags = cols(rep);
    let mut toggles: Vec<u32> = Vec::new();
    let mut expand: Option<String> = None;
    egui::ScrollArea::vertical()
        .id_salt("farm")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 14.0;
            // Use available_width inside the ScrollArea so the right 1px card border is never clipped.
            let w = (ui.available_width() - 2.0).max(320.0);
            for (n, f) in farms.iter().enumerate() {
                let is_open = f.name == open;
                let rows: Vec<usize> = f.rows.clone();
                let h = if is_open {
                    HEAD_H + COLS_H + rows.len() as f32 * ROW_H + 40.0
                } else {
                    54.0
                };
                let (r, _) = ui.allocate_exact_size(vec2(w, h), egui::Sense::hover());
                if !ui.is_rect_visible(r) {
                    continue;
                }
                let p = ui.painter().clone();
                let dim = f.upgrades == 0;
                if is_open && n == 0 {
                    // Keep item rows on neutral SURFACE for full red/green gain contrast,
                    // while highlighting the #1 header strip and card frame in Blaze Orange.
                    p.rect_filled(r, 6.0, SURFACE);
                    p.rect_filled(
                        Rect::from_min_size(r.min, vec2(r.width(), HEAD_H)),
                        egui::CornerRadius {
                            nw: 6,
                            ne: 6,
                            sw: 0,
                            se: 0,
                        },
                        ORANGE_BG,
                    );
                    p.rect_stroke(r, 6.0, Stroke::new(1.5, ORANGE), StrokeKind::Inside);
                } else {
                    card(&p, r);
                }
                let head = Rect::from_min_size(
                    r.min,
                    vec2(r.width(), if is_open { HEAD_H } else { r.height() }),
                );
                let hr = ui
                    .interact(
                        head,
                        ui.scope_id().with(("farm-head", n)),
                        egui::Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                if hr.has_focus() {
                    focus_ring(&p, head.shrink(1.5), 4.0);
                }
                if hr.clicked() {
                    expand = Some(f.name.clone());
                }
                let x = r.left() + 16.0;
                let title = format!("#{} · {}", n + 1, f.name.to_uppercase());
                let tcol = if dim { MUTED } else if n == 0 { ORANGE } else { INK };
                let tr = p.layout_job(job(&title, display(14.0), tcol, 1.4));
                let tw = tr.size().x + 18.0;
                let ty = if is_open { head.top() + 17.0 } else { head.center().y - 9.0 };
                // Crisp vector expand/collapse chevron (never depends on Unicode font glyphs).
                let chev_cy = ty + tr.size().y / 2.0;
                let chev_col = if dim { MUTED } else if is_open { ORANGE } else { INK2 };
                let cs = Stroke::new(1.6, chev_col);
                if is_open {
                    p.line_segment([pos2(x, chev_cy - 2.0), pos2(x + 4.0, chev_cy + 2.5)], cs);
                    p.line_segment([pos2(x + 4.0, chev_cy + 2.5), pos2(x + 8.0, chev_cy - 2.0)], cs);
                } else {
                    p.line_segment([pos2(x + 2.0, chev_cy - 4.0), pos2(x + 6.5, chev_cy)], cs);
                    p.line_segment([pos2(x + 6.5, chev_cy), pos2(x + 2.0, chev_cy + 4.0)], cs);
                }
                p.galley(pos2(x + 16.0, ty), tr, tcol);
                let kind = match f.kind {
                    SourceKind::Dungeon => "M+ dungeon",
                    SourceKind::Raid => "Raid",
                    SourceKind::Delves => "Delves",
                    k => k.label(),
                };
                let mut parts: Vec<(String, egui::FontId, egui::Color32)> = vec![(format!("{kind} · "), bf(13.0), INK2)];
                if dim {
                    parts.push((format!("no real upgrades · {} within noise", f.noise), bf(13.0), MUTED));
                } else {
                    parts.push(("run it for ".into(), bf(13.0), INK2));
                    parts.push((format!("{} upgrade{}", f.upgrades, if f.upgrades == 1 { "" } else { "s" }), semi(13.0), INK));
                    parts.push((", best ".into(), bf(13.0), INK2));
                    parts.push((gain_text(f.best), monob(13.0), WIN));
                    parts.push((", sum ".into(), bf(13.0), INK2));
                    parts.push((gain_text(f.sum), monob(13.0), WIN));
                }
                let mut jb = egui::text::LayoutJob::default();
                for (t, fo, c) in &parts {
                    jb.append(t, 0.0, egui::TextFormat { font_id: fo.clone(), color: *c, ..Default::default() });
                }
                jb.wrap.max_rows = 1;
                jb.wrap.max_width = r.width() - tw - 60.0;
                let gj = p.layout_job(jb);
                p.galley(pos2(r.right() - 16.0 - gj.size().x, ty + 9.0 - gj.size().y / 2.0), gj, INK2);
                if !is_open {
                    continue;
                }
                hline(&p, r.left(), r.right(), r.top() + HEAD_H);
                // Columns.
                let val_w = if r.width() < 900.0 { 64.0 } else { 76.0 };
                let wh_w = if r.width() < 900.0 { 132.0 } else { 166.0 };
                let right = r.right() - 16.0;
                let wh_r = (right - wh_w, right);
                let mut vx = wh_r.0 - 30.0;
                let mut cols_x = Vec::new();
                for t in tags.iter().rev() {
                    cols_x.push((*t, vx));
                    vx -= val_w;
                }
                let yh = r.top() + HEAD_H + COLS_H / 2.0;
                caption(&p, pos2(x + 28.0, yh), Align2::LEFT_CENTER, "ITEM · BOSS · SLOT");
                for (t, cx) in &cols_x {
                    caption(&p, pos2(*cx, yh), Align2::RIGHT_CENTER, t.short());
                }
                let axis = Axis::fit(
                    rows.iter()
                        .filter_map(|&i| focus_delta(&rep.rows[i], rep, app.focus).map(|d| (d.pct, d.err))),
                );
                whisker_ticks(&p, Rect::from_min_max(pos2(wh_r.0, yh - 8.0), pos2(wh_r.1, yh + 8.0)), axis, yh);
                hline(&p, r.left(), r.right(), r.top() + HEAD_H + COLS_H);
                let mut y = r.top() + HEAD_H + COLS_H;
                for &i in &rows {
                    let row = &rep.rows[i];
                    let rr = Rect::from_min_size(pos2(r.left() + 1.0, y), vec2(r.width() - 2.0, ROW_H));
                    let resp = row_hover(ui, rr, ("farm-row", n, i));
                    let p = ui.painter().clone();
                    let noise = row.noise();
                    if let Some(id) = row.item_id
                        && row.items.len() == 1
                        && checkbox(ui, pos2(x + 7.0, rr.center().y), ids.contains(&id), ("t", n, i))
                    {
                        toggles.push(id);
                    }
                    let tx = x + 28.0;
                    let (tc, sc) = if noise { (MUTED, MUTED) } else { (INK, INK2) };
                    let item_w = cols_x.last().map(|c| c.1 - val_w).unwrap_or(right) - tx - 10.0;
                    text_at(&p, pos2(tx, rr.top() + 16.0), Align2::LEFT_CENTER, &row.title, semi(14.0), tc, item_w);
                    let boss = row.info.as_ref().and_then(|i| i.boss.clone());
                    let slot = row.slot.as_deref().map(slot_label).unwrap_or_default();
                    let sub = [boss, Some(slot)].into_iter().flatten().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ");
                    text_at(&p, pos2(tx, rr.top() + 34.0), Align2::LEFT_CENTER, &sub, bf(12.0), sc, item_w);
                    let cy = rr.center().y;
                    for (t, cx) in &cols_x {
                        if let Some(d) = row.deltas.get(t) {
                            text_at(&p, pos2(*cx, cy), Align2::RIGHT_CENTER, &gain_text(d.pct), monob(13.0), gain_color(d.pct, d.noise() || noise), val_w);
                        }
                    }
                    if let Some(d) = focus_delta(row, rep, app.focus) {
                        let wr = Rect::from_min_max(pos2(wh_r.0, cy - 8.0), pos2(wh_r.1, cy + 8.0));
                        whisker(&p, wr, axis, d.pct, d.err, gain_color(d.pct, d.noise()), d.noise());
                    }
                    hline(&p, rr.left(), rr.right(), rr.bottom());
                    resp.on_hover_ui(|ui| row_tooltip(ui, row));
                    y += ROW_H;
                }
                text_at(
                    &p,
                    pos2(x, y + 20.0),
                    Align2::LEFT_CENTER,
                    "Checked items go into the KeystoneLoot string in the right rail. Click another source to open it.",
                    bf(13.0),
                    INK2,
                    r.width() - 32.0,
                );
            }
        });
    for id in toggles {
        app.toggle_target(id);
    }
    if let Some(e) = expand {
        app.expanded = Some(e);
    }
}

// ---------------------------------------------------------------- Talents

pub fn talents(app: &mut App, ui: &mut Ui, body: Rect) {
    let Some(t) = app.talents().cloned() else {
        let p = ui.painter();
        card(p, body);
        p.text(
            body.center() - vec2(0.0, 10.0),
            Align2::CENTER_CENTER,
            "No talent sim yet",
            display(20.0),
            INK,
        );
        p.text(
            body.center() + vec2(0.0, 18.0),
            Align2::CENTER_CENTER,
            "Sim saved loadouts as profilesets (talents=...) and they are ranked here.",
            bf(14.0),
            INK2,
        );
        return;
    };
    let rep = &t.report;
    let (verdict, detail) = crate::app::talent_verdict(Some(rep), true);
    let best_tal = rank::best_talents(rep);
    let hero = Rect::from_min_size(body.min, vec2(body.width(), 108.0));
    let p = ui.painter().clone();
    if best_tal.is_some() {
        hot_card(&p, hero);
    } else {
        card(&p, hero);
    }
    let mut copy: Option<(String, String)> = None;
    let x = hero.left() + 20.0;
    let btn_reserve = if best_tal.and_then(|b| b.talents.as_ref()).is_some() {
        148.0
    } else {
        0.0
    };
    text_at(
        &p,
        pos2(x, hero.top() + 20.0),
        Align2::LEFT_TOP,
        &format!(
            "RUN {} · {}",
            rep.run_id.to_uppercase(),
            ymd(t.run.modified)
        ),
        display(12.0),
        ORANGE,
        hero.width() - 40.0 - btn_reserve,
    );
    text_at(
        &p,
        pos2(x, hero.top() + 40.0),
        Align2::LEFT_TOP,
        &verdict,
        display(24.0),
        INK,
        hero.width() - 40.0 - btn_reserve,
    );
    text_at(
        &p,
        pos2(x, hero.top() + 76.0),
        Align2::LEFT_TOP,
        &detail,
        bf(14.0),
        INK2,
        hero.width() - 40.0 - btn_reserve,
    );
    if let Some(best) = best_tal
        && let Some(ts) = &best.talents
    {
        let br = Rect::from_min_size(
            pos2(hero.right() - 20.0 - 126.0, hero.center().y - 18.0),
            vec2(126.0, 36.0),
        );
        let b = ui
            .interact(
                br,
                ui.scope_id().with("copy-best-tal"),
                egui::Sense::click(),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("Copy recommended talent import string");
        p.rect_filled(br, 4.0, if b.hovered() { ORANGE_HI } else { ORANGE });
        if b.has_focus() {
            focus_ring(&p, br, 4.0);
        }
        p.text(
            br.center(),
            Align2::CENTER_CENTER,
            "COPY BUILD",
            display(13.0),
            BG,
        );
        if b.clicked() {
            copy = Some((best.title.clone(), ts.clone()));
        }
    }
    let table = Rect::from_min_max(pos2(body.left(), hero.bottom() + 16.0), body.right_bottom());
    let rows: Vec<usize> = (0..rep.rows.len()).collect();
    talent_table(ui, table, rep, app.focus, &rows, &mut copy);
    if let Some((name, s)) = copy {
        ui.ctx().copy_text(s);
        app.toast(ui, format!("Copied talent string: {name}"));
    }
}

fn talent_table(
    ui: &mut Ui,
    r: Rect,
    rep: &Report,
    focus: Focus,
    rows: &[usize],
    copy: &mut Option<(String, String)>,
) {
    let p = ui.painter().clone();
    card(&p, r);
    heading(
        &p,
        pos2(r.left() + 16.0, r.top() + 17.0),
        "TALENT BUILDS",
        INK,
    );
    text_at(
        &p,
        pos2(r.right() - 16.0, r.top() + 24.0),
        Align2::RIGHT_CENTER,
        &format!("vs equipped build · {}", focus_caption(rep, focus)),
        bf(13.0),
        INK2,
        r.width() * 0.6,
    );
    hline(&p, r.left(), r.right(), r.top() + HEAD_H);
    let tags = cols(rep);
    let right = r.right() - 22.0;
    let btn_w = 70.0;
    let pill_w = 104.0;
    let narrow = r.width() < 900.0;
    let wh_w = if narrow { 132.0 } else { 180.0 };
    let val_w = if narrow { 62.0 } else { 78.0 };
    let wh = (
        right - btn_w - pill_w - 14.0 - wh_w,
        right - btn_w - pill_w - 14.0,
    );
    let mut cols_x = Vec::new();
    let mut vx = wh.0 - 22.0;
    for t in tags.iter().rev() {
        cols_x.push((*t, vx));
        vx -= val_w;
    }
    let x = r.left() + 16.0;
    let yh = r.top() + HEAD_H + COLS_H / 2.0;
    caption(&p, pos2(x, yh), Align2::LEFT_CENTER, "BUILD");
    for (t, cx) in &cols_x {
        caption(&p, pos2(*cx, yh), Align2::RIGHT_CENTER, t.short());
    }
    let axis = Axis::fit(
        rows.iter()
            .filter_map(|&i| focus_delta(&rep.rows[i], rep, focus).map(|d| (d.pct, d.err))),
    );
    whisker_ticks(
        &p,
        Rect::from_min_max(pos2(wh.0, yh - 8.0), pos2(wh.1, yh + 8.0)),
        axis,
        yh,
    );
    hline(&p, r.left(), r.right(), r.top() + HEAD_H + COLS_H);
    let item_w = (vx - x - 8.0).max(120.0);
    let list = Rect::from_min_max(
        pos2(r.left() + 1.0, r.top() + HEAD_H + COLS_H + 1.0),
        pos2(r.right() - 1.0, r.bottom() - 1.0),
    );
    at(ui, list, |ui| {
        egui::ScrollArea::vertical()
            .id_salt("talents")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                let row_w = ui.available_width().max(200.0);
                for &i in rows {
                    let row = &rep.rows[i];
                    let (rr, _) = ui.allocate_exact_size(vec2(row_w, ROW_H), egui::Sense::hover());
                    if !ui.is_rect_visible(rr) {
                        continue;
                    }
                    let resp = row_hover(ui, rr, ("tal", i));
                    let p = ui.painter().clone();
                    let noise = row.noise();
                    let (tc, sc) = if noise { (MUTED, MUTED) } else { (INK, INK2) };
                    text_at(
                        &p,
                        pos2(x, rr.top() + 16.0),
                        Align2::LEFT_CENTER,
                        &row.title,
                        semi(14.0),
                        tc,
                        item_w,
                    );
                    let sub = row
                        .talents
                        .as_deref()
                        .map(|t| format!("{}…", truncate_chars(t, 28)))
                        .unwrap_or_else(|| row.subtitle.clone());
                    text_at(
                        &p,
                        pos2(x, rr.top() + 34.0),
                        Align2::LEFT_CENTER,
                        &sub,
                        mono(12.0),
                        sc,
                        item_w,
                    );
                    let cy = rr.center().y;
                    for (t, cx) in &cols_x {
                        if let Some(d) = row.deltas.get(t) {
                            text_at(
                                &p,
                                pos2(*cx, cy),
                                Align2::RIGHT_CENTER,
                                &gain_text(d.pct),
                                monob(13.0),
                                gain_color(d.pct, d.noise() || noise),
                                val_w,
                            );
                        }
                    }
                    if let Some(d) = focus_delta(row, rep, focus) {
                        whisker(
                            &p,
                            Rect::from_min_max(pos2(wh.0, cy - 8.0), pos2(wh.1, cy + 8.0)),
                            axis,
                            d.pct,
                            d.err,
                            gain_color(d.pct, d.noise()),
                            d.noise(),
                        );
                    }
                    let (txt, col, dashed) = if row.score.is_none() {
                        ("NOT SIMMED", MUTED, true)
                    } else if noise {
                        ("WITHIN NOISE", MUTED, true)
                    } else if row.score.is_some_and(|s| s.pct > 0.0) {
                        ("BETTER", WIN, false)
                    } else {
                        ("WORSE", LOSS, false)
                    };
                    pill(
                        &p,
                        pos2(right - btn_w - 8.0, cy),
                        Align2::RIGHT_CENTER,
                        txt,
                        col,
                        dashed,
                    );
                    if let Some(ts) = &row.talents {
                        let br =
                            Rect::from_min_size(pos2(right - btn_w, cy - 13.0), vec2(btn_w, 26.0));
                        let b = ui
                            .interact(
                                br,
                                ui.scope_id().with(("copy-tal", i)),
                                egui::Sense::click(),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                        p.rect_filled(br, 4.0, if b.hovered() { SURFACE2 } else { WELL });
                        p.rect_stroke(br, 4.0, Stroke::new(1.0, BORDER_HI), StrokeKind::Inside);
                        if b.has_focus() {
                            focus_ring(&p, br, 4.0);
                        }
                        p.text(br.center(), Align2::CENTER_CENTER, "COPY", monob(12.0), INK);
                        if b.clicked() {
                            *copy = Some((row.title.clone(), ts.clone()));
                        }
                    }
                    hline(&p, rr.left(), rr.right(), rr.bottom());
                    resp.on_hover_ui(|ui| row_tooltip(ui, row));
                }
            });
    });
}

// ---------------------------------------------------------------- Runs

pub fn runs(app: &mut App, ui: &mut Ui, body: Rect) {
    let Some(ch) = app.cur().cloned() else { return };
    let gear_id = app.gear().map(|g| g.run.id.clone());
    let tal_id = app.talents().map(|g| g.run.id.clone());
    let p = ui.painter().clone();
    card(&p, body);
    heading(
        &p,
        pos2(body.left() + 16.0, body.top() + 17.0),
        "SIM RUNS",
        INK,
    );
    let sub_r = text_at(
        &p,
        pos2(body.right() - 16.0, body.top() + 24.0),
        Align2::RIGHT_CENTER,
        &format!(
            "{} · {} runs · click a run to show it",
            ch.key,
            ch.runs.len()
        ),
        bf(13.0),
        INK2,
        body.width() * 0.72,
    );
    ui.interact(sub_r, ui.scope_id().with("runs-dir"), egui::Sense::hover())
        .on_hover_text(ch.dir.display().to_string());
    hline(&p, body.left(), body.right(), body.top() + HEAD_H);
    let x = body.left() + 16.0;
    let yh = body.top() + HEAD_H + COLS_H / 2.0;
    // Responsive right-anchored columns so 5 stage pills (1T..DS) never collide with SETS at 1180x720.
    let right_col = body.right() - 22.0;
    let c_date = right_col - 76.0;
    let c_sets = c_date - 102.0;
    let stage_budget = 192.0;
    let c_stage = (c_sets - 44.0 - stage_budget).max(x + 220.0);
    let c_kind = (c_stage - 82.0).max(x + 140.0);
    caption(&p, pos2(x, yh), Align2::LEFT_CENTER, "RUN");
    caption(&p, pos2(c_kind, yh), Align2::LEFT_CENTER, "KIND");
    caption(&p, pos2(c_stage, yh), Align2::LEFT_CENTER, "STAGES");
    caption(&p, pos2(c_sets, yh), Align2::RIGHT_CENTER, "SETS");
    caption(&p, pos2(c_date, yh), Align2::RIGHT_CENTER, "DATE");
    hline(&p, body.left(), body.right(), body.top() + HEAD_H + COLS_H);
    let list = Rect::from_min_max(
        pos2(body.left() + 1.0, body.top() + HEAD_H + COLS_H + 1.0),
        pos2(body.right() - 1.0, body.bottom() - 1.0),
    );
    let mut pick: Option<(String, RunKind)> = None;
    at(ui, list, |ui| {
        egui::ScrollArea::vertical()
            .id_salt("runs")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                let row_w = ui.available_width().max(200.0);
                for (i, rd) in ch.runs.iter().enumerate() {
                    let (rr, _) = ui.allocate_exact_size(vec2(row_w, 40.0), egui::Sense::hover());
                    if !ui.is_rect_visible(rr) {
                        continue;
                    }
                    let resp = row_click(ui, rr, ("run", i))
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    let p = ui.painter().clone();
                    let active =
                        Some(&rd.run.id) == gear_id.as_ref() || Some(&rd.run.id) == tal_id.as_ref();
                    if active {
                        p.rect_filled(rr, 0.0, ORANGE_BG);
                        p.rect_filled(
                            Rect::from_min_size(rr.min, vec2(3.0, rr.height())),
                            0.0,
                            ORANGE,
                        );
                    }
                    let cy = rr.center().y;
                    let mut name = rd.run.id.clone();
                    if rd.run.meta.is_some() {
                        name.push_str("  ·  meta");
                    }
                    text_at(
                        &p,
                        pos2(x, cy),
                        Align2::LEFT_CENTER,
                        &name,
                        semi(14.0),
                        INK,
                        c_kind - x - 10.0,
                    );
                    let (k, kc) = match rd.report.kind {
                        RunKind::Gear => ("Gear", INK2),
                        RunKind::Talents => ("Talents", INFO),
                        RunKind::Baseline => ("Baseline", MUTED),
                    };
                    text_at(
                        &p,
                        pos2(c_kind, cy),
                        Align2::LEFT_CENTER,
                        k,
                        bf(13.0),
                        kc,
                        100.0,
                    );
                    let mut sx = c_stage;
                    for t in Tag::ALL {
                        if rd.run.stages.contains_key(&t) {
                            let badge_lbl = match t {
                                Tag::Slice => "DS",
                                _ => t.short(),
                            };
                            let pr = pill(
                                &p,
                                pos2(sx, cy),
                                Align2::LEFT_CENTER,
                                badge_lbl,
                                INK2,
                                false,
                            );
                            sx = pr.right() + 4.0;
                        }
                    }
                    text_at(
                        &p,
                        pos2(c_sets, cy),
                        Align2::RIGHT_CENTER,
                        &rd.sets().to_string(),
                        mono(13.0),
                        INK2,
                        60.0,
                    );
                    text_at(
                        &p,
                        pos2(c_date, cy),
                        Align2::RIGHT_CENTER,
                        &ymd(rd.run.modified),
                        mono(13.0),
                        INK2,
                        110.0,
                    );
                    let is_gear_active = Some(&rd.run.id) == gear_id.as_ref();
                    let is_tal_active = Some(&rd.run.id) == tal_id.as_ref();
                    let state = if !rd.report.stage_errors.is_empty() {
                        ("ERROR", LOSS)
                    } else if is_gear_active && is_tal_active {
                        ("SHOWN", ORANGE)
                    } else if is_gear_active {
                        ("GEAR", ORANGE)
                    } else if is_tal_active {
                        ("TALENTS", INFO)
                    } else {
                        ("", INK2)
                    };
                    if !state.0.is_empty() {
                        pill(
                            &p,
                            pos2(right_col, cy),
                            Align2::RIGHT_CENTER,
                            state.0,
                            state.1,
                            false,
                        );
                    }
                    hline(&p, rr.left(), rr.right(), rr.bottom());
                    if resp.clicked() {
                        pick = Some((rd.run.id.clone(), rd.report.kind));
                    }
                    if !rd.report.stage_errors.is_empty() {
                        resp.on_hover_text(rd.report.stage_errors.join("\n"));
                    }
                }
            });
    });
    if let Some((id, kind)) = pick {
        let key = ch.key.clone();
        app.select_run(key, id, kind);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CharData, RunData};
    use engine::items::ItemInfo;
    use engine::rank::{Baseline, Delta};
    use engine::runs::Run;
    use engine::simc_input::ItemSpec;
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    fn run_frame(size: (f32, f32), mut draw_fn: impl FnMut(&mut Ui, Rect)) -> usize {
        let ctx = egui::Context::default();
        install(&ctx);
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(size.0, size.1))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(BG))
                .show(ui, |ui| {
                    let body =
                        Rect::from_min_size(pos2(20.0, 60.0), vec2(size.0 - 40.0, size.1 - 80.0));
                    at(ui, body, |ui| draw_fn(ui, body));
                });
        });
        let shapes = out.shapes.len();
        out.textures_delta.clear();
        shapes
    }

    fn make_item(slot: &str, id: u32) -> ItemSpec {
        ItemSpec {
            slot: slot.into(),
            id,
            ilevel: Some(334),
            strict_valid: true,
            ..Default::default()
        }
    }

    fn make_row(
        name: &str,
        title: &str,
        slot: Option<&str>,
        origin: Origin,
        item_id: Option<u32>,
        info: Option<ItemInfo>,
        (pct_rt, pct_1t, err): (f64, f64, f64),
    ) -> Row {
        let mut deltas = BTreeMap::new();
        deltas.insert(
            Tag::Route,
            Delta {
                pct: pct_rt,
                err,
                dps: pct_rt * 10_000.0,
            },
        );
        deltas.insert(
            Tag::T5,
            Delta {
                pct: pct_rt * 0.9,
                err,
                dps: pct_rt * 9_000.0,
            },
        );
        deltas.insert(
            Tag::T1,
            Delta {
                pct: pct_1t,
                err,
                dps: pct_1t * 8_000.0,
            },
        );
        let score = Some(Delta {
            pct: pct_rt,
            err,
            dps: pct_rt * 10_000.0,
        });
        Row {
            name: name.into(),
            title: title.into(),
            subtitle: slot.unwrap_or_default().into(),
            slot: slot.map(str::to_string),
            items: match (slot, item_id) {
                (Some(s), Some(id)) => vec![make_item(s, id)],
                _ => Vec::new(),
            },
            info,
            origin,
            talents: (origin == Origin::Talent).then(|| "C4P_SAMPLE_TALENTS".into()),
            deltas,
            score,
            mapped: true,
            replaces: slot.map(|s| format!("Equipped {s}")),
            item_id,
        }
    }

    fn populated_app() -> App {
        let base_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_760_000_000);
        let mut baselines = BTreeMap::new();
        baselines.insert(
            Tag::T1,
            Baseline {
                mean: 1_250_000.0,
                err: 1_100.0,
            },
        );
        baselines.insert(
            Tag::T5,
            Baseline {
                mean: 3_420_000.0,
                err: 2_800.0,
            },
        );
        baselines.insert(
            Tag::Route,
            Baseline {
                mean: 2_610_000.0,
                err: 2_100.0,
            },
        );

        let mut scale_factors = BTreeMap::new();
        let mut sf_rt = BTreeMap::new();
        sf_rt.insert("Mastery".into(), 58.2);
        sf_rt.insert("Crit".into(), 51.4);
        sf_rt.insert("Haste".into(), 49.0);
        sf_rt.insert("Vers".into(), 41.3);
        scale_factors.insert(Tag::Route, sf_rt.clone());
        scale_factors.insert(Tag::T1, sf_rt);

        let gear_rows = vec![
            make_row(
                "bag_ring",
                "Band of the Amani Warlord",
                Some("finger1"),
                Origin::Owned,
                Some(251194),
                Some(ItemInfo {
                    name: "Band of the Amani Warlord".into(),
                    kind: SourceKind::Owned,
                    instance: None,
                    boss: None,
                }),
                (1.85, 1.10, 0.08),
            ),
            make_row(
                "drop_cloak",
                "Cloak of the Restless Tribes",
                Some("back"),
                Origin::Drop,
                Some(159288),
                Some(ItemInfo {
                    name: "Cloak of the Restless Tribes".into(),
                    kind: SourceKind::Dungeon,
                    instance: Some("Altar of Fangs".into()),
                    boss: Some("Hexlord".into()),
                }),
                (1.42, 0.65, 0.07),
            ),
            make_row(
                "drop_waist",
                "Whirling Dervish Sash",
                Some("waist"),
                Origin::Drop,
                Some(159317),
                Some(ItemInfo {
                    name: "Whirling Dervish Sash".into(),
                    kind: SourceKind::Dungeon,
                    instance: Some("Altar of Fangs".into()),
                    boss: Some("Final Boss".into()),
                }),
                (0.75, 0.40, 0.08),
            ),
            make_row(
                "raid_trinket",
                "Lustrous Golden Plumage",
                Some("trinket1"),
                Origin::Drop,
                Some(250215),
                Some(ItemInfo {
                    name: "Lustrous Golden Plumage".into(),
                    kind: SourceKind::Raid,
                    instance: Some("Voidspire".into()),
                    boss: Some("Sun King".into()),
                }),
                (0.05, 0.02, 0.08),
            ),
            make_row(
                "catalyst_legs",
                "Tier Leggings",
                Some("legs"),
                Origin::Catalyst,
                Some(250300),
                Some(ItemInfo {
                    name: "Tier Leggings".into(),
                    kind: SourceKind::Delves,
                    instance: Some("Delves".into()),
                    boss: None,
                }),
                (-0.65, -0.45, 0.07),
            ),
            make_row(
                "combo_best",
                "Cloak + Sash",
                None,
                Origin::Combo,
                None,
                None,
                (2.30, 1.40, 0.09),
            ),
        ];

        let mut stages = BTreeMap::new();
        stages.insert(Tag::T1, PathBuf::from("1t.json"));
        stages.insert(Tag::T5, PathBuf::from("5t.json"));
        stages.insert(Tag::Route, PathBuf::from("rt.json"));

        let gear_run = Arc::new(RunData {
            run: Run {
                id: "scan".into(),
                dir: PathBuf::from("rogue/sub/sims"),
                stages: stages.clone(),
                meta: Some(PathBuf::from("scan_meta.json")),
                modified: base_time,
            },
            report: Report {
                run_id: "scan".into(),
                kind: RunKind::Gear,
                player: "Nemreaper".into(),
                spec: "Subtlety".into(),
                talents: "C4P_BASE".into(),
                ilevel: 334.0,
                baselines: baselines.clone(),
                scale_factors,
                equipped: vec![("back".into(), "Old Cloak".into())],
                rows: gear_rows,
                focus: Focus::MPlus,
                stage_errors: Vec::new(),
            },
            droptimizer_info: None,
        });

        let tal_rows = vec![
            make_row(
                "trickster_aoe",
                "Trickster AoE",
                None,
                Origin::Talent,
                None,
                None,
                (2.15, -0.55, 0.07),
            ),
            make_row(
                "deathstalker",
                "Deathstalker",
                None,
                Origin::Talent,
                None,
                None,
                (0.03, 0.04, 0.08),
            ),
        ];
        let tal_run = Arc::new(RunData {
            run: Run {
                id: "talents".into(),
                dir: PathBuf::from("rogue/sub/sims"),
                stages: stages.clone(),
                meta: None,
                modified: base_time + Duration::from_secs(60),
            },
            report: Report {
                run_id: "talents".into(),
                kind: RunKind::Talents,
                player: "Nemreaper".into(),
                spec: "Subtlety".into(),
                talents: "C4P_BASE".into(),
                ilevel: 334.0,
                baselines: baselines.clone(),
                scale_factors: BTreeMap::new(),
                equipped: Vec::new(),
                rows: tal_rows,
                focus: Focus::Both,
                stage_errors: Vec::new(),
            },
            droptimizer_info: None,
        });

        // Newer stronger gear run to exercise overview's `newer_better` banner, plus an error run.
        let newer_run = Arc::new(RunData {
            run: Run {
                id: "topgear_new".into(),
                dir: PathBuf::from("rogue/sub/Runs/topgear_new"),
                stages: BTreeMap::from([(Tag::Route, PathBuf::from("rt.json"))]),
                meta: None,
                modified: base_time + Duration::from_secs(3600),
            },
            report: Report {
                run_id: "topgear_new".into(),
                kind: RunKind::Gear,
                player: "Nemreaper".into(),
                spec: "Subtlety".into(),
                talents: "C4P_BASE".into(),
                ilevel: 334.0,
                baselines: baselines.clone(),
                scale_factors: BTreeMap::new(),
                equipped: Vec::new(),
                rows: vec![make_row(
                    "mega_combo",
                    "Mega Upgrade",
                    None,
                    Origin::Combo,
                    None,
                    None,
                    (4.20, 2.50, 0.08),
                )],
                focus: Focus::MPlus,
                stage_errors: Vec::new(),
            },
            droptimizer_info: None,
        });

        let error_run = Arc::new(RunData {
            run: Run {
                id: "broken_run".into(),
                dir: PathBuf::from("rogue/sub/Runs/broken_run"),
                stages: BTreeMap::from([(Tag::Slice, PathBuf::from("ds.json"))]),
                meta: None,
                modified: base_time + Duration::from_secs(120),
            },
            report: Report {
                run_id: "broken_run".into(),
                kind: RunKind::Baseline,
                player: "Nemreaper".into(),
                spec: "Subtlety".into(),
                talents: String::new(),
                ilevel: 334.0,
                baselines,
                scale_factors: BTreeMap::new(),
                equipped: Vec::new(),
                rows: Vec::new(),
                focus: Focus::MPlus,
                stage_errors: vec!["Dungeon Slice: truncated JSON".into()],
            },
            droptimizer_info: None,
        });

        let mut app = App::for_test();
        app.loaded = true;
        app.chars.push(CharData {
            key: "rogue/sub_trickster_nemreaper".into(),
            dir: PathBuf::from("rogue/sub_trickster_nemreaper"),
            runs: vec![gear_run, tal_run, newer_run, error_run],
        });
        app
    }

    #[test]
    fn headless_views_render_empty_and_missing_run_states_without_panicking() {
        let mut app = App::for_test();
        app.loaded = true;

        // Completely empty workspace (no characters).
        for draw_tab in [overview, upgrades, farm, talents, runs] {
            let shapes = run_frame((1280.0, 800.0), |ui, body| draw_tab(&mut app, ui, body));
            assert!(shapes > 0 || app.chars.is_empty());
        }

        // Character with a single Baseline run (no gear drops, no talent run).
        app.chars.push(CharData {
            key: "hunter/mm".into(),
            dir: PathBuf::from("hunter/mm"),
            runs: vec![Arc::new(RunData {
                run: Run {
                    id: "quick".into(),
                    dir: PathBuf::from("hunter/mm/Runs/quick"),
                    stages: BTreeMap::from([(Tag::T1, PathBuf::from("1t.json"))]),
                    meta: None,
                    modified: SystemTime::UNIX_EPOCH,
                },
                report: Report {
                    run_id: "quick".into(),
                    kind: RunKind::Baseline,
                    player: "Nemranger".into(),
                    spec: "Marksmanship".into(),
                    talents: String::new(),
                    ilevel: 330.0,
                    baselines: BTreeMap::from([(
                        Tag::T1,
                        Baseline {
                            mean: 1_000_000.0,
                            err: 1_000.0,
                        },
                    )]),
                    scale_factors: BTreeMap::new(),
                    equipped: Vec::new(),
                    rows: Vec::new(),
                    focus: Focus::MPlus,
                    stage_errors: vec!["5 Target: failed to read".into()],
                },
                droptimizer_info: None,
            })],
        });

        for draw_tab in [overview, upgrades, farm, talents, runs] {
            let shapes = run_frame((1280.0, 800.0), |ui, body| draw_tab(&mut app, ui, body));
            assert!(shapes > 0, "expected non-empty shapes for empty/error view");
        }
    }

    #[test]
    fn headless_views_render_populated_states_across_focuses_filters_and_viewports() {
        let mut app = populated_app();

        for focus in [Focus::MPlus, Focus::Raid, Focus::Both] {
            app.set_focus(focus);
            assert!(run_frame((1440.0, 900.0), |ui, body| overview(&mut app, ui, body)) > 0);
            assert!(run_frame((1440.0, 900.0), |ui, body| upgrades(&mut app, ui, body)) > 0);
            assert!(run_frame((1440.0, 900.0), |ui, body| farm(&mut app, ui, body)) > 0);
            assert!(run_frame((1440.0, 900.0), |ui, body| talents(&mut app, ui, body)) > 0);
            assert!(run_frame((1440.0, 900.0), |ui, body| runs(&mut app, ui, body)) > 0);
        }

        // Narrow viewport exercises stacked Upgrades filter rows and compact Farm / Runs layout.
        app.slot_filter = Some("back".into());
        app.source_filter = Some("Drops");
        assert!(run_frame((680.0, 620.0), |ui, body| upgrades(&mut app, ui, body)) > 0);
        assert!(run_frame((680.0, 620.0), |ui, body| farm(&mut app, ui, body)) > 0);
        assert!(run_frame((680.0, 620.0), |ui, body| runs(&mut app, ui, body)) > 0);
    }

    #[test]
    fn s5_truncate_chars_handles_multibyte_boundary_without_panicking() {
        // 27 ASCII bytes + 3-byte UTF-8 star ('★' spans bytes 27..30, crossing byte 28).
        let s = format!("{}★trailing", "A".repeat(27));
        assert!(!s.is_char_boundary(28));
        let out = truncate_chars(&s, 28);
        assert_eq!(out, format!("{}★", "A".repeat(27)));
        assert_eq!(out.chars().count(), 28);

        // Short strings stay intact.
        assert_eq!(truncate_chars("short", 28), "short");
    }

    #[test]
    fn f1_hero_tiles_fit_at_1180x720_with_minimum_12px_typography() {
        struct PlacedText {
            text: String,
            rect: Rect,
            min_font: f32,
            elided: bool,
        }
        fn walk(shape: &egui::Shape, out: &mut Vec<PlacedText>) {
            match shape {
                egui::Shape::Text(ts) => {
                    let min_font = ts
                        .galley
                        .job
                        .sections
                        .iter()
                        .map(|s| s.format.font_id.size)
                        .fold(f32::INFINITY, f32::min);
                    let rect = ts.galley.rect.translate(ts.pos.to_vec2());
                    let rendered: String = ts.galley.rows.iter().map(|r| r.text()).collect();
                    let elided = rendered.contains('…') && !ts.galley.job.text.contains('…');
                    out.push(PlacedText {
                        text: ts.galley.job.text.clone(),
                        rect,
                        min_font,
                        elided,
                    });
                }
                egui::Shape::Vec(children) => {
                    for ch in children {
                        walk(ch, out);
                    }
                }
                _ => {}
            }
        }

        // Build a Dungeon Slice variant (no M+ Route stage) so F10/F11 are explicitly guarded.
        let mut slice_app = populated_app();
        if let Some(ch) = slice_app.chars.first_mut() {
            for r in &mut ch.runs {
                let mut run = (**r).clone();
                if let Some(p) = run.run.stages.remove(&Tag::Route) {
                    run.run.stages.insert(Tag::Slice, p);
                }
                if let Some(b) = run.report.baselines.remove(&Tag::Route) {
                    run.report.baselines.insert(Tag::Slice, b);
                }
                for row in &mut run.report.rows {
                    if let Some(d) = row.deltas.remove(&Tag::Route) {
                        row.deltas.insert(Tag::Slice, d);
                    }
                }
                *r = Arc::new(run);
            }
        }

        for (case_name, mut app, expect_slice) in [
            ("route", populated_app(), false),
            ("slice", slice_app, true),
        ] {
            app.set_focus(Focus::Both);
            for (w, h) in [(1180.0, 720.0), (1366.0, 768.0), (1440.0, 900.0)] {
                let ctx = egui::Context::default();
                install(&ctx);
                let raw = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(w, h))),
                    ..Default::default()
                };
                let mut out = ctx.run_ui(raw, |ui| {
                    app.run_ui_for_test(ui);
                });
                // Clear textures_delta immediately so assertion failures print cleanly without aborting (F12).
                out.textures_delta.clear();

                let mut texts = Vec::new();
                for cs in &out.shapes {
                    walk(&cs.shape, &mut texts);
                }
                assert!(
                    !texts.is_empty(),
                    "expected rendered text shapes for {case_name} at {w}x{h}"
                );

                for t in &texts {
                    assert!(
                        t.min_font >= 12.0,
                        "[{case_name} {w}x{h}] rendered text '{}' has sub-12px font size {:.2}px",
                        t.text,
                        t.min_font
                    );
                }

                let tile_labels: Vec<&PlacedText> = texts
                    .iter()
                    .filter(|t| {
                        matches!(
                            t.text.as_str(),
                            "1 TARGET"
                                | "2 TARGET"
                                | "3 TARGET"
                                | "5 TARGET"
                                | "8 TARGET"
                                | "M+ ROUTE"
                                | "SLICE"
                        )
                    })
                    .collect();
                let tile_errs: Vec<&PlacedText> = texts
                    .iter()
                    .filter(|t| t.text.starts_with('±') && t.text.contains('.'))
                    .collect();
                assert!(
                    !tile_labels.is_empty(),
                    "[{case_name} {w}x{h}] expected fight-style tile labels in Overview hero"
                );
                if expect_slice {
                    assert!(
                        tile_labels.iter().any(|t| t.text == "SLICE"),
                        "[{case_name} {w}x{h}] expected concise 'SLICE' tile label for Dungeon Slice"
                    );
                }
                for lbl in &tile_labels {
                    assert!(
                        !lbl.elided,
                        "[{case_name} {w}x{h}] tile label '{}' must not clip or elide",
                        lbl.text
                    );
                    let pair = tile_errs
                        .iter()
                        .filter(|e| (e.rect.center().y - lbl.rect.center().y).abs() < 4.0)
                        .filter(|e| {
                            e.rect.left() > lbl.rect.left()
                                && e.rect.left() - lbl.rect.left() < 146.0
                        })
                        .min_by(|a, b| a.rect.left().total_cmp(&b.rect.left()));
                    if let Some(err) = pair {
                        assert!(
                            lbl.rect.right() <= err.rect.left() + 0.5,
                            "[{case_name} {w}x{h}] tile label '{}' (right={:.1}) overlaps error '{}' (left={:.1})",
                            lbl.text,
                            lbl.rect.right(),
                            err.text,
                            err.rect.left()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn f14_overview_hero_copy_build_is_demoted_so_copy_string_is_sole_solid_orange_cta() {
        let mut app = populated_app();
        // Ensure the talent run outscores gear runs and carries a talent string so Overview
        // renders the HeroChoice::Talent `COPY BUILD` button alongside KeystoneLoot `COPY STRING`.
        if let Some(ch) = app.chars.first_mut() {
            // Keep `scan` (which has M+ dungeon drop targets for KeystoneLoot COPY STRING) as the
            // active gear run rather than `topgear_new` (which has only a combo row).
            ch.runs.retain(|r| r.run.id != "topgear_new");
            for r in &mut ch.runs {
                let mut run = (**r).clone();
                run.report.spec = "Subtlety Rogue".into();
                if run.report.kind == RunKind::Talents
                    && let Some(top) = run.report.rows.first_mut()
                {
                    top.talents = Some("C4P_TRICKSTER_AOE".into());
                    for d in top.deltas.values_mut() {
                        d.pct = 6.5;
                    }
                    if let Some(s) = &mut top.score {
                        s.pct = 6.5;
                    }
                }
                *r = Arc::new(run);
            }
        }
        app.set_focus(Focus::MPlus);
        let ctx = egui::Context::default();
        install(&ctx);
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            app.run_ui_for_test(ui);
        });
        out.textures_delta.clear();

        let mut copy_build_center = None;
        let mut copy_string_center = None;
        let mut filled_rects: Vec<(Rect, egui::Color32, Stroke)> = Vec::new();

        fn walk(
            shape: &egui::Shape,
            copy_build_center: &mut Option<egui::Pos2>,
            copy_string_center: &mut Option<egui::Pos2>,
            filled_rects: &mut Vec<(Rect, egui::Color32, Stroke)>,
        ) {
            match shape {
                egui::Shape::Text(ts) => {
                    let rect = ts.galley.rect.translate(ts.pos.to_vec2());
                    if ts.galley.job.text == "COPY BUILD" {
                        *copy_build_center = Some(rect.center());
                    } else if ts.galley.job.text == "COPY STRING" {
                        *copy_string_center = Some(rect.center());
                    }
                }
                egui::Shape::Rect(rs) => {
                    filled_rects.push((rs.rect, rs.fill, rs.stroke));
                }
                egui::Shape::Vec(children) => {
                    for ch in children {
                        walk(ch, copy_build_center, copy_string_center, filled_rects);
                    }
                }
                _ => {}
            }
        }

        for cs in &out.shapes {
            walk(
                &cs.shape,
                &mut copy_build_center,
                &mut copy_string_center,
                &mut filled_rects,
            );
        }

        let cb = copy_build_center.expect("Overview talent-win hero must render COPY BUILD");
        let cs = copy_string_center.expect("Overview rail must render COPY STRING");

        let cb_orange_fill = filled_rects
            .iter()
            .any(|(r, fill, _)| r.contains(cb) && *fill == ORANGE);
        assert!(
            !cb_orange_fill,
            "Overview hero COPY BUILD must not use solid ORANGE fill"
        );
        let cb_ember_fill = filled_rects
            .iter()
            .any(|(r, fill, _)| r.contains(cb) && *fill == ORANGE_BG);
        let cb_border = filled_rects
            .iter()
            .any(|(r, _, stroke)| r.contains(cb) && stroke.width >= 1.0 && stroke.color == BRONZE);
        assert!(
            cb_ember_fill && cb_border,
            "Overview hero COPY BUILD must render as a subtle ember bordered button (ORANGE_BG + BRONZE border)"
        );

        let cs_orange_fill = filled_rects
            .iter()
            .any(|(r, fill, _)| r.contains(cs) && *fill == ORANGE);
        assert!(
            cs_orange_fill,
            "KeystoneLoot COPY STRING must remain solid ORANGE CTA on Overview"
        );
    }

    #[test]
    fn f15_farm_next_bars_stay_proportional_for_tiny_gains_and_safe_at_zero() {
        let tiny_farms = vec![
            rank::FarmSource {
                name: "Maisara Caverns".into(),
                kind: SourceKind::Dungeon,
                upgrades: 2,
                noise: 0,
                best: 0.008,
                sum: 0.012,
                rows: Vec::new(),
            },
            rank::FarmSource {
                name: "Seat of the Triumvirate".into(),
                kind: SourceKind::Dungeon,
                upgrades: 1,
                noise: 0,
                best: 0.004,
                sum: 0.004,
                rows: Vec::new(),
            },
            rank::FarmSource {
                name: "Windrunner Spire".into(),
                kind: SourceKind::Dungeon,
                upgrades: 1,
                noise: 0,
                best: 0.000_01,
                sum: 0.000_01,
                rows: Vec::new(),
            },
            rank::FarmSource {
                name: "Zero Noise".into(),
                kind: SourceKind::Dungeon,
                upgrades: 0,
                noise: 3,
                best: 0.0,
                sum: 0.0,
                rows: Vec::new(),
            },
        ];

        let max_best = farm_max_best(&tiny_farms);
        assert!(
            (max_best - 0.008).abs() < 1e-12,
            "max_best must not be floored at 0.01, got {max_best}"
        );
        let w_top = farm_bar_width(0.008, max_best, 200.0);
        let w_half = farm_bar_width(0.004, max_best, 200.0);
        let w_micro = farm_bar_width(0.000_01, max_best, 200.0);
        assert!(
            (w_top - 200.0).abs() < 1e-4,
            "top bar must span full track: {w_top}"
        );
        assert!(
            (w_half - 100.0).abs() < 1e-4,
            "half-gain bar must be strictly 50% width: {w_half}"
        );
        assert!(
            (w_micro - 0.25).abs() < 1e-4 && w_micro < 2.0,
            "micro-gain bar must remain strictly proportional without 2px floor: {w_micro}"
        );

        // Zero, negative, and NaN inputs must return 0.0 safely without NaN/panic.
        assert_eq!(farm_bar_width(0.005, 0.0, 200.0), 0.0);
        assert_eq!(farm_bar_width(0.0, 0.0, 200.0), 0.0);
        assert_eq!(farm_bar_width(-0.01, 0.01, 200.0), 0.0);
        assert_eq!(farm_bar_width(f64::NAN, 0.01, 200.0), 0.0);
        assert_eq!(farm_bar_width(0.01, f64::NAN, 200.0), 0.0);
        assert_eq!(farm_max_best(&[]), 0.0);

        // Verify painted WIN bar widths in headless farm_next render.
        let ctx = egui::Context::default();
        install(&ctx);
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(400.0, 400.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            let r = Rect::from_min_size(pos2(0.0, 0.0), vec2(360.0, 360.0));
            let _ = farm_next(ui, r, &tiny_farms[..2]);
        });
        out.textures_delta.clear();

        let mut win_bars: Vec<f32> = Vec::new();
        fn collect_win_bars(shape: &egui::Shape, out: &mut Vec<f32>) {
            match shape {
                egui::Shape::Rect(rs) if rs.fill == WIN && (rs.rect.height() - 4.0).abs() < 0.1 => {
                    out.push(rs.rect.width());
                }
                egui::Shape::Vec(children) => {
                    for ch in children {
                        collect_win_bars(ch, out);
                    }
                }
                _ => {}
            }
        }
        for cs in &out.shapes {
            collect_win_bars(&cs.shape, &mut win_bars);
        }
        assert_eq!(win_bars.len(), 2, "expected 2 painted WIN bars");
        let ratio = win_bars[1] / win_bars[0];
        assert!(
            (ratio - 0.5).abs() < 1e-3,
            "painted Farm Next bar widths must preserve 0.004/0.008 == 0.5 ratio, got {ratio:.4} ({:?})",
            win_bars
        );
    }
}
