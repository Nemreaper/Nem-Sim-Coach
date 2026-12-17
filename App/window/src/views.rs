//! The five pages: Overview, Upgrades, Farm Targets, Talents, Runs.
use crate::app::{App, Tab, cols, focus_tag, row_tag, ymd};
use crate::draw::*;
use crate::theme::body as bf;
use crate::theme::*;
use eframe::egui::{self, Align2, Rect, Stroke, StrokeKind, Ui, pos2, vec2};
use engine::items::SourceKind;
use engine::rank::{self, Focus, Origin, Report, Row, RunKind};
use engine::simc_json::Tag;

const ROW_H: f32 = 50.0;
const HEAD_H: f32 = 48.0;
const COLS_H: f32 = 32.0;

fn slot_label(s: &str) -> String {
    match s {
        "finger1" => "Ring 1".into(),
        "finger2" => "Ring 2".into(),
        "trinket1" => "Trinket 1".into(),
        "trinket2" => "Trinket 2".into(),
        "main_hand" => "Main hand".into(),
        "off_hand" => "Off hand".into(),
        s => {
            let mut c = s.chars();
            c.next()
                .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
                .unwrap_or_default()
        }
    }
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
    let rep = &g.report;
    let hero = Rect::from_min_size(body.min, vec2(body.width(), 146.0));
    hero_card(ui, hero, rep, app.focus);
    let mut lower_top = hero.bottom() + 16.0;
    let weights_info = rep.focus_scale_factors().or_else(|| {
        app.cur()?
            .runs
            .iter()
            .filter(|r| !r.report.scale_factors.is_empty())
            .max_by_key(|r| r.run.modified)
            .and_then(|r| r.report.focus_scale_factors())
    });
    if let Some((stage_lbl, weights)) = weights_info {
        let sw_r = Rect::from_min_size(pos2(body.left(), lower_top), vec2(body.width(), 38.0));
        stat_weights_bar(ui, sw_r, &stage_lbl, &weights);
        lower_top = sw_r.bottom() + 14.0;
    }
    let farm_w = 300.0f32.min(body.width() * 0.34);
    let table = Rect::from_min_max(
        pos2(body.left(), lower_top),
        pos2(body.right() - farm_w - 16.0, body.bottom()),
    );
    let farm_r = Rect::from_min_max(pos2(table.right() + 16.0, lower_top), body.right_bottom());
    let rows: Vec<usize> = (0..rep.rows.len()).collect();
    gains_table(
        ui,
        table,
        rep,
        app.focus,
        &rows,
        "GAINS BY FIGHT STYLE",
        &focus_caption(rep, app.focus),
        false,
    );
    if let Some(name) = farm_next(ui, farm_r, rep) {
        app.expanded = Some(name);
        app.tab = Tab::Farm;
    }
}

fn stat_weights_bar(ui: &mut Ui, r: Rect, stage_label: &str, weights: &[(String, f64)]) {
    let p = ui.painter();
    card(p, r);
    let cy = r.center().y;
    let hx = r.left() + 16.0;
    let h_galley = p.layout_job(job("STAT WEIGHTS", display(12.5), ORANGE, 1.4));
    let hw = h_galley.size().x;
    p.galley(pos2(hx, cy - h_galley.size().y / 2.0), h_galley, ORANGE);

    let stage_r = text_at(
        p,
        pos2(r.right() - 16.0, cy),
        Align2::RIGHT_CENTER,
        stage_label,
        bf(12.5),
        INK2,
        140.0,
    );
    let summary = weights
        .iter()
        .map(|(k, v)| format!("{k} {v:.2}"))
        .collect::<Vec<_>>()
        .join("  ·  ");
    let vx = hx + hw + 18.0;
    let vw = (stage_r.left() - vx - 12.0).max(80.0);
    text_at(p, pos2(vx, cy), Align2::LEFT_CENTER, &summary, mono(13.0), INK, vw);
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
        _ => (slot.to_uppercase(), r.title.clone()),
    }
}

fn hero_card(ui: &mut Ui, r: Rect, rep: &Report, focus: Focus) {
    let p = ui.painter().clone();
    let top = rank::top_action(rep);
    if top.is_some() {
        hot_card(&p, r);
    } else {
        card(&p, r);
    }
    let x = r.left() + 20.0;
    let tiles = cols(rep);
    let tile_w = if r.width() < 900.0 { 112.0 } else { 148.0 };
    let tiles_w = tiles.len() as f32 * (tile_w + 8.0);
    let text_w = (r.width() - 40.0 - tiles_w - 16.0).max(200.0);
    let Some(row) = top else {
        text_at(
            &p,
            pos2(x, r.top() + 22.0),
            Align2::LEFT_TOP,
            "NOTHING TO CHANGE",
            display(12.5),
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
        let n = rep.rows.len();
        let noise = rep.rows.iter().filter(|x| x.noise()).count();
        paragraph(
            &p,
            pos2(x, r.top() + 88.0),
            text_w,
            &[(
                &format!(
                    "{n} changes tested in run {}. {noise} are within noise; the rest lose DPS.",
                    rep.run_id
                ),
                bf(14.5),
                INK2,
            )],
        );
        return;
    };
    let b = badge(&p, pos2(x, r.top() + 18.0), "#1 ACTION");
    let (eyebrow, title) = action_words(row);
    p.galley(
        pos2(b.right() + 12.0, b.center().y - 8.0),
        {
            let mut j = job(&eyebrow, display(12.5), ORANGE, 1.4);
            j.wrap.max_width = text_w - b.width() - 12.0;
            j.wrap.break_anywhere = true;
            j.wrap.overflow_character = Some('…');
            p.layout_job(j)
        },
        ORANGE,
    );
    text_at(
        &p,
        pos2(x, r.top() + 50.0),
        Align2::LEFT_TOP,
        &title,
        display(if r.width() < 900.0 { 23.0 } else { 27.0 }),
        INK,
        text_w,
    );
    // Detail sentence: slot and what it replaces, then the best farm source.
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
    parts.push((first, bf(14.5), INK2));
    let farms = rank::farm_sources(rep);
    let next = farms.iter().find(|f| {
        f.upgrades > 0 && Some(&f.name) != row.info.as_ref().and_then(|i| i.instance.as_ref())
    });
    if let Some(f) = next {
        parts.push(("Then farm ".into(), bf(14.5), INK2));
        parts.push((f.name.clone(), semi(14.5), INK));
        parts.push((
            format!(
                ": {} upgrade{}, best {}.",
                f.upgrades,
                if f.upgrades == 1 { "" } else { "s" },
                gain_text(f.best)
            ),
            bf(14.5),
            INK2,
        ));
    }
    let refs: Vec<(&str, egui::FontId, egui::Color32)> = parts
        .iter()
        .map(|(a, b, c)| (a.as_str(), b.clone(), *c))
        .collect();
    paragraph(&p, pos2(x, r.top() + 92.0), text_w, &refs);
    // Fight-style tiles.
    let ftag = focus_tag(rep, focus);
    let mut tx = r.right() - 20.0 - tiles_w + 8.0;
    let axis = Axis::fit(row.deltas.values().map(|d| (d.pct, d.err)));
    for t in tiles {
        let tr = Rect::from_min_size(pos2(tx, r.top() + 30.0), vec2(tile_w, 80.0));
        let hot = Some(t) == ftag && focus != Focus::Both;
        p.rect_filled(tr, 4.0, WELL);
        p.rect_stroke(
            tr,
            4.0,
            Stroke::new(1.0, if hot { ORANGE } else { BORDER }),
            StrokeKind::Inside,
        );
        p.galley(
            pos2(tr.left() + 10.0, tr.top() + 9.0),
            p.layout_job(job(&t.long().to_uppercase(), semi(10.5), INK2, 1.2)),
            INK2,
        );
        if let Some(d) = row.deltas.get(&t) {
            text_at(
                &p,
                pos2(tr.right() - 10.0, tr.top() + 15.0),
                Align2::RIGHT_CENTER,
                &format!("±{:.2}", d.err),
                mono(10.5),
                MUTED,
                60.0,
            );
            text_at(
                &p,
                pos2(tr.left() + 10.0, tr.top() + 40.0),
                Align2::LEFT_CENTER,
                &gain_text(d.pct),
                monob(21.0),
                gain_color(d.pct, d.noise()),
                tile_w - 20.0,
            );
            let wr = Rect::from_min_size(
                pos2(tr.left() + 10.0, tr.top() + 58.0),
                vec2(tile_w - 20.0, 16.0),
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
                pos2(tr.left() + 10.0, tr.top() + 40.0),
                Align2::LEFT_CENTER,
                "not simmed",
                bf(13.0),
                MUTED,
                tile_w,
            );
        }
        tx += tile_w + 8.0;
    }
}

/// Ranked table with a value column per fight style. `whiskers_all` draws a whisker per
/// style (Upgrades page); otherwise one whisker for the focus style.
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
    heading(&p, pos2(r.left() + 16.0, r.top() + 17.0), title, ORANGE);
    text_at(
        &p,
        pos2(r.right() - 16.0, r.top() + 24.0),
        Align2::RIGHT_CENTER,
        note,
        bf(13.0),
        INK2,
        r.width() * 0.5,
    );
    hline(&p, r.left(), r.right(), r.top() + HEAD_H);
    let tags = cols(rep);
    let ftag = focus_tag(rep, focus);
    let narrow = r.width() < 900.0;
    // Below about 700 px the whisker column gives way to the item names.
    let wh_tags: Vec<Tag> = if whiskers_all && !narrow {
        tags.clone()
    } else if r.width() < 700.0 {
        Vec::new()
    } else {
        ftag.into_iter().collect()
    };
    // Column layout from the right: pill, then per style value (+ whisker).
    let pill_w = 104.0;
    let val_w = 68.0;
    let wh_w = if whiskers_all && !narrow {
        150.0
    } else {
        140.0
    };
    let mut colx: Vec<(Tag, f32, Option<Rect>)> = Vec::new();
    let item_x = r.left() + 16.0;
    let mut x = r.right() - 16.0 - pill_w - 8.0;
    // Lay out whiskers and values right-to-left, then flip.
    let mut specs = Vec::new();
    for t in tags.iter().rev() {
        let has_wh = wh_tags.contains(t);
        let wl = if has_wh { x - wh_w } else { x };
        let vr = if has_wh { wl - 26.0 } else { wl };
        specs.push((*t, vr, has_wh.then_some((wl, x))));
        x = vr - val_w;
    }
    let item_w = (x - item_x - 8.0).max(120.0);
    let y_head = r.top() + HEAD_H + COLS_H / 2.0;
    let axis_for = |t: Tag| {
        Axis::fit(
            rows.iter()
                .filter_map(|&i| rep.rows[i].deltas.get(&t).map(|d| (d.pct, d.err))),
        )
    };
    let axes: std::collections::HashMap<Tag, Axis> =
        tags.iter().map(|t| (*t, axis_for(*t))).collect();
    caption(&p, pos2(item_x, y_head), Align2::LEFT_CENTER, "ITEM");
    for (t, vr, wh) in &specs {
        caption(&p, pos2(*vr, y_head), Align2::RIGHT_CENTER, t.short());
        if let Some((a, b)) = wh {
            let wr = Rect::from_min_max(pos2(*a, y_head - 8.0), pos2(*b, y_head + 8.0));
            whisker_ticks(&p, wr, axes[t], y_head);
        }
        colx.push((
            *t,
            *vr,
            wh.map(|(a, b)| Rect::from_min_max(pos2(a, 0.0), pos2(b, 0.0))),
        ));
    }
    hline(&p, r.left(), r.right(), r.top() + HEAD_H + COLS_H);
    let list = Rect::from_min_max(
        pos2(r.left() + 1.0, r.top() + HEAD_H + COLS_H + 1.0),
        pos2(r.right() - 1.0, r.bottom() - 1.0),
    );
    let top_name = rank::top_action(rep).map(|x| x.name.clone());
    at(ui, list, |ui| {
        egui::ScrollArea::vertical()
            .id_salt(("gains", title))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                if rows.is_empty() {
                    let (rr, _) =
                        ui.allocate_exact_size(vec2(list.width(), ROW_H), egui::Sense::hover());
                    text_at(
                        ui.painter(),
                        pos2(item_x, rr.center().y),
                        Align2::LEFT_CENTER,
                        "No items match the filters.",
                        bf(14.0),
                        INK2,
                        list.width(),
                    );
                }
                for &i in rows {
                    let row = &rep.rows[i];
                    let (rr, _) =
                        ui.allocate_exact_size(vec2(list.width(), ROW_H), egui::Sense::hover());
                    if !ui.is_rect_visible(rr) {
                        continue;
                    }
                    let resp = row_hover(ui, rr, ("g", title, i));
                    let p = ui.painter().clone();
                    let is_top = top_name.as_deref() == Some(&row.name);
                    if is_top {
                        p.rect_filled(rr, 0.0, ORANGE_BG);
                        p.rect_filled(
                            Rect::from_min_size(rr.min, vec2(3.0, rr.height())),
                            0.0,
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
                        semi(14.5),
                        tc,
                        item_w,
                    );
                    text_at(
                        &p,
                        pos2(item_x, rr.top() + 34.0),
                        Align2::LEFT_CENTER,
                        &row.subtitle,
                        bf(12.5),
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
                                monob(13.5),
                                gain_color(d.pct, dn || noise),
                                val_w,
                            );
                            if let Some(w) = wh {
                                let wr = Rect::from_min_max(
                                    pos2(w.left(), cy - 8.0),
                                    pos2(w.right(), cy + 8.0),
                                );
                                let ax = axes[t];
                                let c = if is_top && Some(*t) == ftag {
                                    ORANGE
                                } else {
                                    gain_color(d.pct, dn)
                                };
                                whisker(&p, wr, ax, d.pct, d.err, c, dn);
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
                    let (txt, col, dashed) = row_tag(row);
                    pill(
                        &p,
                        pos2(rr.right() - 16.0 - pill_w, cy),
                        Align2::LEFT_CENTER,
                        txt,
                        col,
                        dashed,
                    );
                    hline(&p, rr.left(), rr.right(), rr.bottom());
                    resp.on_hover_ui(|ui| row_tooltip(ui, row));
                }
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

/// Farm Next list on the overview. Returns the source clicked.
fn farm_next(ui: &mut Ui, r: Rect, rep: &Report) -> Option<String> {
    let p = ui.painter().clone();
    card(&p, r);
    heading(
        &p,
        pos2(r.left() + 16.0, r.top() + 17.0),
        "FARM NEXT",
        ORANGE,
    );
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
    let farms = rank::farm_sources(rep);
    let mut y = r.top() + HEAD_H;
    let max_best = farms.iter().map(|f| f.best).fold(0.01, f64::max);
    let mut clicked = None;
    if farms.is_empty() {
        paragraph(
            &p,
            pos2(r.left() + 16.0, y + 16.0),
            r.width() - 32.0,
            &[(
                "This run has no drops with a known source. A drop scan (every dungeon, raid and Delve item per slot) fills this list.",
                bf(13.5),
                INK2,
            )],
        );
        return None;
    }
    for (n, f) in farms.iter().enumerate() {
        let h = 70.0;
        if y + h > r.bottom() - 4.0 {
            let more = farms.len() - n;
            text_at(
                &p,
                pos2(r.left() + 16.0, y + 16.0),
                Align2::LEFT_CENTER,
                &format!("+{more} more on Farm Targets"),
                bf(13.0),
                INK2,
                r.width(),
            );
            break;
        }
        let rr = Rect::from_min_size(pos2(r.left() + 1.0, y), vec2(r.width() - 2.0, h));
        let resp = row_hover(ui, rr, ("farm", n)).on_hover_cursor(egui::CursorIcon::PointingHand);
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
            semi(15.0),
            if dim { MUTED } else { INK },
            gr.left() - nx - 8.0,
        );
        let kind = match f.kind {
            SourceKind::Dungeon => "M+ dungeon",
            SourceKind::Raid => "Raid",
            SourceKind::Delves => "Delves",
            k => k.label(),
        };
        let sub = if dim {
            format!("{kind} · 0 upgrades · {} within noise", f.noise)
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
            bf(12.5),
            if dim { MUTED } else { INK2 },
            right - nx,
        );
        let bar = Rect::from_min_size(pos2(nx, y + 56.0), vec2(right - nx, 4.0));
        p.rect_filled(bar, 2.0, WELL);
        if !dim {
            let w = (bar.width() as f64 * (f.best / max_best)).max(4.0) as f32;
            p.rect_filled(Rect::from_min_size(bar.min, vec2(w, 4.0)), 2.0, WIN);
        }
        hline(&p, rr.left(), rr.right(), rr.bottom());
        if resp.clicked() {
            clicked = Some(f.name.clone());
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

fn slot_group(s: &str) -> &str {
    s.trim_end_matches(['1', '2'])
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
    let mut slot_items: Vec<String> = vec!["All".into()];
    slot_items.extend(groups.iter().map(|s| slot_label(s)));
    let slot_on = app
        .slot_filter
        .as_ref()
        .and_then(|s| groups.iter().position(|g| g == s).map(|i| i + 1))
        .unwrap_or(0);
    let refs: Vec<&str> = slot_items.iter().map(|s| s.as_str()).collect();
    let max_slot_w = segmented_width(&p, &refs).min(body.width() * 0.6);
    let sr = Rect::from_min_size(pos2(x, y), vec2(max_slot_w, 28.0));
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
    let src_on = app
        .source_filter
        .and_then(|s| SOURCES.iter().position(|x| *x == s))
        .unwrap_or(0);
    let srw = segmented_width(&p, &SOURCES).min(body.right() - x);
    let srr = Rect::from_min_size(pos2(x, y), vec2(srw, 28.0));
    if let Some(i) = segmented(ui, srr, &SOURCES, src_on, "sources") {
        app.source_filter = (i > 0).then_some(SOURCES[i]);
    }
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
    let table = Rect::from_min_max(pos2(body.left(), body.top() + 46.0), body.right_bottom());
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
    let farms = rank::farm_sources(rep);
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
    let ftag = focus_tag(rep, app.focus);
    let mut toggles: Vec<u32> = Vec::new();
    let mut expand: Option<String> = None;
    egui::ScrollArea::vertical()
        .id_salt("farm")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 14.0;
            let w = body.width();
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
                    hot_card(&p, r);
                } else {
                    card(&p, r);
                }
                let head = Rect::from_min_size(r.min, vec2(r.width(), if is_open { HEAD_H } else { r.height() }));
                let hr = ui
                    .interact(head, ui.scope_id().with(("farm-head", n)), egui::Sense::click())
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                if hr.clicked() {
                    expand = Some(f.name.clone());
                }
                let x = r.left() + 16.0;
                let title = format!("#{} · {}", n + 1, f.name.to_uppercase());
                let tcol = if dim { MUTED } else if n == 0 { ORANGE } else { INK };
                let tr = p.layout_job(job(&title, display(14.0), tcol, 1.4));
                let tw = tr.size().x;
                let ty = if is_open { head.top() + 17.0 } else { head.center().y - 9.0 };
                p.galley(pos2(x, ty), tr, tcol);
                let kind = match f.kind {
                    SourceKind::Dungeon => "M+ dungeon",
                    SourceKind::Raid => "Raid",
                    SourceKind::Delves => "Delves",
                    k => k.label(),
                };
                let mut parts: Vec<(String, egui::FontId, egui::Color32)> = vec![(format!("{kind} · "), bf(13.5), INK2)];
                if dim {
                    parts.push((format!("no real upgrades · {} within noise", f.noise), bf(13.5), MUTED));
                } else {
                    parts.push(("run it for ".into(), bf(13.5), INK2));
                    parts.push((format!("{} upgrade{}", f.upgrades, if f.upgrades == 1 { "" } else { "s" }), semi(13.5), INK));
                    parts.push((", best ".into(), bf(13.5), INK2));
                    parts.push((gain_text(f.best), monob(13.5), WIN));
                    parts.push((", sum ".into(), bf(13.5), INK2));
                    parts.push((gain_text(f.sum), monob(13.5), WIN));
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
                let val_w = 80.0;
                let wh_w = 170.0;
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
                let axis = Axis::fit(rows.iter().filter_map(|&i| ftag.and_then(|t| rep.rows[i].deltas.get(&t)).map(|d| (d.pct, d.err))));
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
                    text_at(&p, pos2(tx, rr.top() + 16.0), Align2::LEFT_CENTER, &row.title, semi(14.5), tc, item_w);
                    let boss = row.info.as_ref().and_then(|i| i.boss.clone());
                    let slot = row.slot.as_deref().map(slot_label).unwrap_or_default();
                    let sub = [boss, Some(slot)].into_iter().flatten().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ");
                    text_at(&p, pos2(tx, rr.top() + 34.0), Align2::LEFT_CENTER, &sub, bf(12.5), sc, item_w);
                    let cy = rr.center().y;
                    for (t, cx) in &cols_x {
                        if let Some(d) = row.deltas.get(t) {
                            text_at(&p, pos2(*cx, cy), Align2::RIGHT_CENTER, &gain_text(d.pct), monob(13.5), gain_color(d.pct, d.noise() || noise), val_w);
                        }
                    }
                    if let Some(d) = ftag.and_then(|t| row.deltas.get(&t)) {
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
    let (verdict, detail) = crate::app::talent_verdict(Some(rep));
    let hero = Rect::from_min_size(body.min, vec2(body.width(), 108.0));
    let p = ui.painter().clone();
    if rank::best_talents(rep).is_some() {
        hot_card(&p, hero);
    } else {
        card(&p, hero);
    }
    let x = hero.left() + 20.0;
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
        hero.width() - 40.0,
    );
    text_at(
        &p,
        pos2(x, hero.top() + 40.0),
        Align2::LEFT_TOP,
        &verdict,
        display(24.0),
        INK,
        hero.width() * 0.6,
    );
    text_at(
        &p,
        pos2(x, hero.top() + 76.0),
        Align2::LEFT_TOP,
        &detail,
        bf(14.0),
        INK2,
        hero.width() - 40.0,
    );
    let table = Rect::from_min_max(pos2(body.left(), hero.bottom() + 16.0), body.right_bottom());
    let rows: Vec<usize> = (0..rep.rows.len()).collect();
    let mut copy: Option<(String, String)> = None;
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
        ORANGE,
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
    let ftag = focus_tag(rep, focus);
    let right = r.right() - 16.0;
    let btn_w = 70.0;
    let pill_w = 116.0;
    let wh = (
        right - btn_w - pill_w - 16.0 - 180.0,
        right - btn_w - pill_w - 16.0,
    );
    let mut cols_x = Vec::new();
    let mut vx = wh.0 - 30.0;
    for t in tags.iter().rev() {
        cols_x.push((*t, vx));
        vx -= 80.0;
    }
    let x = r.left() + 16.0;
    let yh = r.top() + HEAD_H + COLS_H / 2.0;
    caption(&p, pos2(x, yh), Align2::LEFT_CENTER, "BUILD");
    for (t, cx) in &cols_x {
        caption(&p, pos2(*cx, yh), Align2::RIGHT_CENTER, t.short());
    }
    let axis = Axis::fit(rows.iter().filter_map(|&i| {
        ftag.and_then(|t| rep.rows[i].deltas.get(&t))
            .map(|d| (d.pct, d.err))
    }));
    whisker_ticks(
        &p,
        Rect::from_min_max(pos2(wh.0, yh - 8.0), pos2(wh.1, yh + 8.0)),
        axis,
        yh,
    );
    hline(&p, r.left(), r.right(), r.top() + HEAD_H + COLS_H);
    let mut y = r.top() + HEAD_H + COLS_H;
    let item_w = vx - x;
    for &i in rows {
        let row = &rep.rows[i];
        if y + ROW_H > r.bottom() {
            break;
        }
        let rr = Rect::from_min_size(pos2(r.left() + 1.0, y), vec2(r.width() - 2.0, ROW_H));
        let resp = row_hover(ui, rr, ("tal", i));
        let noise = row.noise();
        let (tc, sc) = if noise { (MUTED, MUTED) } else { (INK, INK2) };
        text_at(
            &p,
            pos2(x, rr.top() + 16.0),
            Align2::LEFT_CENTER,
            &row.title,
            semi(14.5),
            tc,
            item_w,
        );
        let sub = row
            .talents
            .as_deref()
            .map(|t| format!("{}…", &t[..t.len().min(28)]))
            .unwrap_or_else(|| row.subtitle.clone());
        text_at(
            &p,
            pos2(x, rr.top() + 34.0),
            Align2::LEFT_CENTER,
            &sub,
            mono(11.5),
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
                    monob(13.5),
                    gain_color(d.pct, d.noise() || noise),
                    80.0,
                );
            }
        }
        if let Some(d) = ftag.and_then(|t| row.deltas.get(&t)) {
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
        let (txt, col, dashed) = if noise {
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
            let br = Rect::from_min_size(pos2(right - btn_w, cy - 13.0), vec2(btn_w, 26.0));
            let b = ui
                .interact(
                    br,
                    ui.scope_id().with(("copy-tal", i)),
                    egui::Sense::click(),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            p.rect_filled(br, 4.0, if b.hovered() { SURFACE2 } else { WELL });
            p.rect_stroke(br, 4.0, Stroke::new(1.0, BORDER_HI), StrokeKind::Inside);
            p.text(br.center(), Align2::CENTER_CENTER, "COPY", monob(11.5), INK);
            if b.clicked() {
                *copy = Some((row.title.clone(), ts.clone()));
            }
        }
        hline(&p, rr.left(), rr.right(), rr.bottom());
        resp.on_hover_ui(|ui| row_tooltip(ui, row));
        y += ROW_H;
    }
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
        ORANGE,
    );
    text_at(
        &p,
        pos2(body.right() - 16.0, body.top() + 24.0),
        Align2::RIGHT_CENTER,
        &format!(
            "{} · {} runs · click a run to show it",
            ch.dir.display(),
            ch.runs.len()
        ),
        bf(13.0),
        INK2,
        body.width() * 0.7,
    );
    hline(&p, body.left(), body.right(), body.top() + HEAD_H);
    let x = body.left() + 16.0;
    let yh = body.top() + HEAD_H + COLS_H / 2.0;
    let c_kind = x + 300.0;
    let c_stage = c_kind + 110.0;
    let c_sets = body.right() - 260.0;
    let c_date = body.right() - 150.0;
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
                for (i, rd) in ch.runs.iter().enumerate() {
                    let (rr, _) =
                        ui.allocate_exact_size(vec2(list.width(), 40.0), egui::Sense::hover());
                    if !ui.is_rect_visible(rr) {
                        continue;
                    }
                    let resp = row_hover(ui, rr, ("run", i))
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
                        bf(13.5),
                        kc,
                        100.0,
                    );
                    let mut sx = c_stage;
                    for t in Tag::ALL {
                        if rd.run.stages.contains_key(&t) {
                            let pr = pill(
                                &p,
                                pos2(sx, cy),
                                Align2::LEFT_CENTER,
                                t.code().to_uppercase().as_str(),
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
                    let state = if !rd.report.stage_errors.is_empty() {
                        ("ERROR", LOSS)
                    } else if active {
                        ("SHOWN", ORANGE)
                    } else {
                        ("", INK2)
                    };
                    if !state.0.is_empty() {
                        pill(
                            &p,
                            pos2(rr.right() - 16.0, cy),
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
        match kind {
            RunKind::Talents => {
                app.talent_sel.insert(key, id);
                app.tab = Tab::Talents;
            }
            _ => {
                app.gear_sel.insert(key, id);
                app.expanded = None;
                app.tab = Tab::Overview;
            }
        }
    }
}
