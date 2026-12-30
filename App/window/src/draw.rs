//! Painter helpers: cards, spaced headings, pills, segmented controls, whiskers.
use crate::theme::*;
use eframe::egui::{
    self, Align2, Color32, FontId, Galley, Painter, Pos2, Rect, Response, Sense, Stroke,
    StrokeKind, Ui, pos2, text::LayoutJob, vec2,
};
use std::sync::Arc;

pub fn job(text: &str, font: FontId, color: Color32, spacing: f32) -> LayoutJob {
    let mut j = LayoutJob::single_section(
        text.to_owned(),
        egui::TextFormat {
            font_id: font,
            color,
            extra_letter_spacing: spacing,
            ..Default::default()
        },
    );
    j.wrap.max_rows = 1;
    j
}

/// One line of text cut to `max_w` with an ellipsis.
pub fn fit(painter: &Painter, text: &str, font: FontId, color: Color32, max_w: f32) -> Arc<Galley> {
    let mut j = LayoutJob::single_section(
        text.to_owned(),
        egui::TextFormat {
            font_id: font,
            color,
            ..Default::default()
        },
    );
    j.wrap.max_width = max_w.max(8.0);
    j.wrap.max_rows = 1;
    j.wrap.break_anywhere = true;
    j.wrap.overflow_character = Some('…');
    painter.layout_job(j)
}

/// Text placed by an anchor, cut to `max_w`. Returns its rect.
pub fn text_at(
    p: &Painter,
    pos: Pos2,
    anchor: Align2,
    text: &str,
    font: FontId,
    color: Color32,
    max_w: f32,
) -> Rect {
    let g = fit(p, text, font, color, max_w);
    let rect = anchor.anchor_size(pos, g.size());
    p.galley(rect.min, g, color);
    rect
}

/// Wrapped paragraph from rich sections. Returns its height.
pub fn paragraph(p: &Painter, pos: Pos2, width: f32, parts: &[(&str, FontId, Color32)]) -> f32 {
    let mut j = LayoutJob::default();
    for (t, f, c) in parts {
        j.append(
            t,
            0.0,
            egui::TextFormat {
                font_id: f.clone(),
                color: *c,
                ..Default::default()
            },
        );
    }
    j.wrap.max_width = width;
    let g = p.layout_job(j);
    let h = g.size().y;
    p.galley(pos, g, INK);
    h
}

/// Spaced upper-case section heading, e.g. "GAINS BY FIGHT STYLE".
pub fn heading(p: &Painter, pos: Pos2, text: &str, color: Color32) -> Rect {
    let g = p.layout_job(job(text, display(13.0), color, 1.6));
    let r = Rect::from_min_size(pos, g.size());
    p.galley(pos, g, color);
    r
}

/// Small spaced caption, e.g. column headers.
pub fn caption(p: &Painter, pos: Pos2, anchor: Align2, text: &str) -> Rect {
    let g = p.layout_job(job(text, semi(12.0), MUTED, 1.0));
    let r = anchor.anchor_size(pos, g.size());
    p.galley(r.min, g, MUTED);
    r
}

pub fn card(p: &Painter, rect: Rect) {
    p.rect_filled(rect, 10.0, SURFACE);
    p.rect_stroke(rect, 10.0, Stroke::new(1.0, BORDER), StrokeKind::Inside);
}

/// Primary hero card: neutral `SURFACE` card with `1px BORDER` perimeter and a `3px ORANGE` left
/// accent bar.
pub fn hot_card(p: &Painter, rect: Rect) {
    p.rect_filled(rect, 10.0, SURFACE);
    p.rect_stroke(rect, 10.0, Stroke::new(1.0, BORDER), StrokeKind::Inside);
    p.rect_filled(
        Rect::from_min_max(
            pos2(rect.left(), rect.top() + 1.0),
            pos2(rect.left() + 3.0, rect.bottom() - 1.0),
        ),
        egui::CornerRadius {
            nw: 10,
            sw: 10,
            ne: 0,
            se: 0,
        },
        ORANGE,
    );
}

/// Crisp keyboard focus ring for custom-painted interactive controls.
pub fn focus_ring(p: &Painter, rect: Rect, rounding: f32) {
    p.rect_stroke(
        rect.expand(1.5),
        rounding + 1.0,
        Stroke::new(1.5, ORANGE_HI),
        StrokeKind::Outside,
    );
}

/// Bordered tag, e.g. "IN BAGS". `dashed` draws the within-noise style. Returns its rect.
pub fn pill(p: &Painter, pos: Pos2, anchor: Align2, text: &str, fg: Color32, dashed: bool) -> Rect {
    let g = p.layout_job(job(text, monob(12.0), fg, 0.6));
    let rect = anchor.anchor_size(pos, g.size() + vec2(14.0, 6.0));
    if dashed {
        dashed_rect(p, rect, Stroke::new(1.0, BORDER_HI));
    } else {
        p.rect_filled(rect, 4.0, WELL);
        let stroke_col = if fg == INK2 || fg == MUTED {
            BORDER_HI
        } else {
            fg.gamma_multiply(0.6)
        };
        p.rect_stroke(rect, 4.0, Stroke::new(1.0, stroke_col), StrokeKind::Inside);
    }
    p.galley(rect.center() - g.size() / 2.0, g, fg);
    rect
}

/// Subtle ember badge, e.g. "#1 ACTION" (leaves solid ORANGE exclusively for primary CTAs).
pub fn badge(p: &Painter, pos: Pos2, text: &str) -> Rect {
    let g = p.layout_job(job(text, monob(12.0), ORANGE_TEXT, 0.8));
    let rect = Rect::from_min_size(pos, g.size() + vec2(14.0, 6.0));
    p.rect_filled(rect, 4.0, ORANGE_BG);
    p.rect_stroke(rect, 4.0, Stroke::new(1.0, ORANGE), StrokeKind::Inside);
    p.galley(rect.center() - g.size() / 2.0, g, ORANGE_TEXT);
    rect
}

pub fn dashed_rect(p: &Painter, r: Rect, s: Stroke) {
    let dash = 4.0;
    let gap = 3.0;
    for (a, b) in [
        (r.left_top(), r.right_top()),
        (r.right_top(), r.right_bottom()),
        (r.right_bottom(), r.left_bottom()),
        (r.left_bottom(), r.left_top()),
    ] {
        p.extend(egui::Shape::dashed_line(&[a, b], s, dash, gap));
    }
}

/// Clickable text tab inside the recessed top-bar pill container with ember tint and orange
/// bottom indicator when active.
pub fn tab(ui: &mut Ui, rect: Rect, text: &str, on: bool, id: &str) -> Response {
    let resp = ui.interact(rect, ui.scope_id().with(("tab", id)), Sense::click());
    let p = ui.painter();
    if on {
        p.rect_filled(rect, 6.0, ORANGE_BG);
        p.rect_filled(
            Rect::from_min_max(
                pos2(rect.left() + 4.0, rect.bottom() - 2.0),
                pos2(rect.right() - 4.0, rect.bottom()),
            ),
            0.0,
            ORANGE,
        );
    } else if resp.hovered() {
        p.rect_filled(rect, 6.0, SURFACE_HI);
    }
    if resp.has_focus() {
        focus_ring(p, rect, 6.0);
    }
    p.text(
        rect.center(),
        Align2::CENTER_CENTER,
        text,
        semi(14.0),
        if on || resp.hovered() { INK } else { MUTED },
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Width a tab needs for its text.
pub fn tab_width(p: &Painter, text: &str) -> f32 {
    p.layout_no_wrap(text.to_owned(), semi(14.0), INK).size().x + 24.0
}

/// Neutral segmented control (`SURFACE_HI` + `BORDER_HI` active segment, no competing orange bar).
/// Returns the index clicked, if any.
pub fn segmented(ui: &mut Ui, rect: Rect, items: &[&str], on: usize, id: &str) -> Option<usize> {
    let p = ui.painter().clone();
    p.rect_filled(rect, 6.0, WELL);
    p.rect_stroke(rect, 6.0, Stroke::new(1.0, BORDER), StrokeKind::Inside);
    let widths: Vec<f32> = items
        .iter()
        .map(|t| p.layout_no_wrap((*t).to_owned(), semi(13.0), INK).size().x + 18.0)
        .collect();
    let scale = rect.width() / widths.iter().sum::<f32>();
    let mut x = rect.left();
    let mut clicked = None;
    for (i, t) in items.iter().enumerate() {
        let w = widths[i] * scale;
        let r = Rect::from_min_size(pos2(x, rect.top()), vec2(w, rect.height())).shrink(2.0);
        x += w;
        let resp = ui
            .interact(r, ui.scope_id().with((id, i)), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        if i == on {
            p.rect_filled(r, 4.0, SURFACE_HI);
            p.rect_stroke(r, 4.0, Stroke::new(1.0, BORDER_HI), StrokeKind::Inside);
        } else if resp.hovered() {
            p.rect_filled(r, 4.0, SURFACE);
        }
        if resp.has_focus() {
            focus_ring(&p, r, 4.0);
        }
        p.text(
            r.center(),
            Align2::CENTER_CENTER,
            *t,
            semi(13.0),
            if i == on || resp.hovered() {
                INK
            } else {
                MUTED
            },
        );
        if resp.clicked() {
            clicked = Some(i);
        }
    }
    clicked
}

/// Width a segmented control needs.
pub fn segmented_width(p: &Painter, items: &[&str]) -> f32 {
    items
        .iter()
        .map(|t| p.layout_no_wrap((*t).to_owned(), semi(13.0), INK).size().x + 18.0)
        .sum::<f32>()
        .max(items.len() as f32 * 44.0)
}

/// Checkbox square. Returns true when clicked.
pub fn checkbox(
    ui: &mut Ui,
    center: Pos2,
    on: bool,
    id: impl std::hash::Hash + std::fmt::Debug,
) -> bool {
    let r = Rect::from_center_size(center, vec2(14.0, 14.0));
    let resp = ui
        .interact(
            r.expand(4.0),
            ui.scope_id().with(("check", id)),
            Sense::click(),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let p = ui.painter();
    p.rect_filled(r, 2.0, WELL);
    p.rect_stroke(
        r,
        2.0,
        Stroke::new(1.5, if on { INK } else { BORDER_HI }),
        StrokeKind::Inside,
    );
    if on {
        p.rect_filled(r.shrink(3.5), 1.0, INK);
    }
    if resp.has_focus() {
        focus_ring(p, r, 2.0);
    }
    resp.clicked()
}

/// Axis of a whisker column, in percent.
#[derive(Clone, Copy)]
pub struct Axis {
    pub lo: f64,
    pub hi: f64,
}

impl Axis {
    /// Covers every gain +-1 sigma and zero, with ticks at whole percents.
    /// Soft-clamps extreme negative losses so positive upgrades keep readable whisker room.
    pub fn fit(values: impl Iterator<Item = (f64, f64)>) -> Axis {
        let (mut lo, mut hi) = (-0.5f64, 1.0f64);
        for (v, e) in values {
            lo = lo.min(v - e);
            hi = hi.max(v + e);
        }
        let hi_c = (hi + 0.15).min(25.0);
        let lo_floor = -(hi_c * 1.4).clamp(2.2, 5.0);
        Axis {
            lo: (lo - 0.15).max(lo_floor),
            hi: hi_c,
        }
    }
    pub fn x(&self, r: Rect, v: f64) -> f32 {
        let t = ((v - self.lo) / (self.hi - self.lo)).clamp(0.0, 1.0);
        r.left() + r.width() * t as f32
    }
    /// Tick values to label: 0 and whole steps.
    pub fn ticks(&self) -> Vec<f64> {
        let span = self.hi - self.lo;
        let step = if span > 12.0 {
            5.0
        } else if span > 5.0 {
            2.0
        } else {
            1.0
        };
        let mut t = (self.lo / step).ceil() * step;
        let mut out = Vec::new();
        while t <= self.hi {
            out.push(t);
            t += step;
        }
        out
    }
}

/// Gain whisker: a shaded noise band (+-2 sigma around zero), the zero line, a +-1 sigma bar
/// with caps and a dot. `hollow` draws the within-noise dot. Off-scale values draw an arrow cue.
pub fn whisker(p: &Painter, r: Rect, axis: Axis, pct: f64, err: f64, color: Color32, hollow: bool) {
    let y = r.center().y;
    let x0 = axis.x(r, 0.0);
    let band = 2.0 * err;
    let b = Rect::from_min_max(
        pos2(axis.x(r, -band), y - 7.0),
        pos2(axis.x(r, band), y + 7.0),
    );
    p.rect_filled(b, 1.0, GRID);
    p.line_segment(
        [pos2(x0, y - 8.0), pos2(x0, y + 8.0)],
        Stroke::new(1.0, BORDER_HI),
    );
    if pct < axis.lo {
        let lx = r.left() + 2.0;
        let s = Stroke::new(1.5, color);
        p.line_segment([pos2(lx + 4.5, y - 3.5), pos2(lx, y)], s);
        p.line_segment([pos2(lx + 4.5, y + 3.5), pos2(lx, y)], s);
        p.line_segment([pos2(lx + 1.0, y), pos2(lx + 9.0, y)], s);
        return;
    }
    if pct > axis.hi {
        let rx = r.right() - 2.0;
        let s = Stroke::new(1.5, color);
        p.line_segment([pos2(rx - 4.5, y - 3.5), pos2(rx, y)], s);
        p.line_segment([pos2(rx - 4.5, y + 3.5), pos2(rx, y)], s);
        p.line_segment([pos2(rx - 9.0, y), pos2(rx - 1.0, y)], s);
        return;
    }
    let (a, c) = (axis.x(r, pct - err), axis.x(r, pct + err));
    let s = Stroke::new(1.5, color);
    // Suppress vertical end-caps when the ±1σ span falls inside the dot diameter so tight-error
    // sims render as crisp circles rather than square-edged artifacts.
    if (c - a) > 10.0 {
        p.line_segment([pos2(a, y), pos2(c, y)], s);
        p.line_segment([pos2(a, y - 4.0), pos2(a, y + 4.0)], s);
        p.line_segment([pos2(c, y - 4.0), pos2(c, y + 4.0)], s);
    } else if (c - a) > 7.0 {
        p.line_segment([pos2(a, y), pos2(c, y)], s);
    }
    let x = axis.x(r, pct);
    if hollow {
        p.circle_filled(pos2(x, y), 3.75, SURFACE);
        p.circle_stroke(pos2(x, y), 3.75, Stroke::new(1.5, color));
    } else {
        p.circle_filled(pos2(x, y), 3.75, color);
    }
}

/// Tick labels above a whisker column.
pub fn whisker_ticks(p: &Painter, r: Rect, axis: Axis, y: f32) {
    for t in axis.ticks() {
        let label = if t == 0.0 {
            "0".to_string()
        } else {
            format!("{t:+.0}%")
        };
        caption(p, pos2(axis.x(r, t), y), Align2::CENTER_CENTER, &label);
    }
}

pub fn gain_text(pct: f64) -> String {
    let s = format!("{pct:+.2}%");
    s.replace('-', "−")
}

pub fn thousands(v: f64) -> String {
    let n = v.round() as i64;
    let s = n.abs().to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    if n < 0 { format!("−{out}") } else { out }
}

/// Color of a gain: green for a real gain, red for a real loss, muted inside noise.
pub fn gain_color(pct: f64, noise: bool) -> Color32 {
    if noise {
        MUTED
    } else if pct > 0.0 {
        WIN
    } else {
        LOSS
    }
}

/// Places a child UI at `rect`.
pub fn at<R>(ui: &mut Ui, rect: Rect, add: impl FnOnce(&mut Ui) -> R) -> R {
    ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
        ui.set_clip_rect(rect.intersect(ui.clip_rect()));
        add(ui)
    })
    .inner
}

/// Hover-sensitive passive display row (does not steal keyboard Tab focus).
pub fn row_hover(ui: &mut Ui, rect: Rect, id: impl std::hash::Hash + std::fmt::Debug) -> Response {
    let resp = ui.interact(rect, ui.scope_id().with(("row", id)), Sense::hover());
    if resp.hovered() {
        ui.painter().rect_filled(rect, 0.0, SURFACE_HI);
    }
    resp
}

/// Clickable full-width row with hover highlight and keyboard focus ring.
pub fn row_click(ui: &mut Ui, rect: Rect, id: impl std::hash::Hash + std::fmt::Debug) -> Response {
    let resp = ui.interact(rect, ui.scope_id().with(("row-click", id)), Sense::click());
    if resp.hovered() {
        ui.painter().rect_filled(rect, 0.0, SURFACE_HI);
    }
    if resp.has_focus() {
        focus_ring(ui.painter(), rect.shrink(1.5), 2.0);
    }
    resp
}

pub fn hline(p: &Painter, x0: f32, x1: f32, y: f32) {
    p.line_segment([pos2(x0, y), pos2(x1, y)], Stroke::new(1.0, ROW_LINE));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn axis_fit_ticks_and_x_handle_narrow_wide_and_extreme_ranges() {
        let narrow = Axis::fit([(0.8, 0.1), (-0.2, 0.1)].into_iter());
        assert!(narrow.lo < 0.0 && narrow.hi > 0.8);
        assert!(narrow.ticks().contains(&0.0));

        let medium = Axis::fit([(4.5, 0.2), (-2.0, 0.2)].into_iter());
        let med_ticks = medium.ticks();
        assert!(med_ticks.contains(&0.0));
        assert!(
            med_ticks
                .windows(2)
                .all(|w| (w[1] - w[0] - 2.0).abs() < 1e-6)
        );

        let wide = Axis::fit([(40.0, 0.5), (-30.0, 0.5)].into_iter());
        assert!(
            (wide.hi - 25.0).abs() < 1e-6,
            "extreme positive gains should clamp at +25%"
        );
        assert!(
            (wide.lo - (-5.0)).abs() < 1e-6,
            "extreme negative losses should soft-clamp at -5%"
        );
        let wide_ticks = wide.ticks();
        assert!(
            wide_ticks
                .windows(2)
                .all(|w| (w[1] - w[0] - 5.0).abs() < 1e-6)
        );

        let rect = Rect::from_min_size(pos2(100.0, 0.0), vec2(200.0, 16.0));
        assert_eq!(wide.x(rect, wide.lo - 10.0), rect.left());
        assert_eq!(wide.x(rect, wide.hi + 10.0), rect.right());
    }

    #[test]
    fn gain_text_thousands_and_gain_color_format_and_classify_correctly() {
        assert_eq!(gain_text(1.25), "+1.25%");
        assert_eq!(gain_text(-0.42), "−0.42%");
        assert_eq!(thousands(0.0), "0");
        assert_eq!(thousands(999.0), "999");
        assert_eq!(thousands(1234.6), "1,235");
        assert_eq!(thousands(1_234_567.0), "1,234,567");
        assert_eq!(thousands(-42_500.0), "−42,500");

        assert_eq!(gain_color(2.0, true), MUTED);
        assert_eq!(gain_color(2.0, false), WIN);
        assert_eq!(gain_color(-1.0, false), LOSS);
        assert_eq!(gain_color(0.0, false), LOSS);
    }

    #[test]
    fn headless_draw_primitives_render_without_panics() {
        let ctx = egui::Context::default();
        install(&ctx);
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1000.0, 700.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(BG))
                .show(ui, |ui| {
                    let p = ui.painter().clone();
                    card(
                        &p,
                        Rect::from_min_size(pos2(10.0, 10.0), vec2(300.0, 120.0)),
                    );
                    hot_card(
                        &p,
                        Rect::from_min_size(pos2(320.0, 10.0), vec2(300.0, 120.0)),
                    );
                    focus_ring(
                        &p,
                        Rect::from_min_size(pos2(16.0, 16.0), vec2(80.0, 24.0)),
                        4.0,
                    );
                    heading(&p, pos2(20.0, 20.0), "SECTION", ORANGE);
                    caption(&p, pos2(20.0, 44.0), Align2::LEFT_CENTER, "COLUMN");
                    text_at(
                        &p,
                        pos2(20.0, 64.0),
                        Align2::LEFT_CENTER,
                        "Very long item title that must ellipsize cleanly",
                        semi(14.0),
                        INK,
                        90.0,
                    );
                    let para_h = paragraph(
                        &p,
                        pos2(20.0, 80.0),
                        240.0,
                        &[("Gain ", body(13.0), INK2), ("+1.23%", monob(13.0), WIN)],
                    );
                    assert!(para_h > 0.0);

                    pill(
                        &p,
                        pos2(340.0, 30.0),
                        Align2::LEFT_CENTER,
                        "IN BAGS",
                        WIN,
                        false,
                    );
                    pill(
                        &p,
                        pos2(440.0, 30.0),
                        Align2::LEFT_CENTER,
                        "NOISE",
                        MUTED,
                        true,
                    );
                    badge(&p, pos2(340.0, 60.0), "#1 ACTION");
                    hline(&p, 10.0, 600.0, 150.0);

                    let tw = tab_width(&p, "Overview");
                    assert!(tw > 28.0);
                    let _ = tab(
                        ui,
                        Rect::from_min_size(pos2(10.0, 160.0), vec2(tw, 32.0)),
                        "Overview",
                        true,
                        "ov",
                    );
                    let _ = tab(
                        ui,
                        Rect::from_min_size(pos2(20.0 + tw, 160.0), vec2(tw, 32.0)),
                        "Upgrades",
                        false,
                        "up",
                    );

                    let seg_items = ["M+", "Raid", "Both"];
                    let sw = segmented_width(&p, &seg_items);
                    assert!(sw >= 132.0);
                    let clicked = segmented(
                        ui,
                        Rect::from_min_size(pos2(10.0, 204.0), vec2(sw, 28.0)),
                        &seg_items,
                        0,
                        "seg",
                    );
                    assert_eq!(clicked, None);

                    assert!(!checkbox(ui, pos2(24.0, 254.0), true, "cb_on"));
                    assert!(!checkbox(ui, pos2(52.0, 254.0), false, "cb_off"));

                    let axis = Axis::fit([(2.5, 0.1), (-1.2, 0.1)].into_iter());
                    let wr = Rect::from_min_size(pos2(10.0, 290.0), vec2(180.0, 16.0));
                    whisker_ticks(&p, wr, axis, 276.0);
                    whisker(&p, wr, axis, 1.5, 0.3, WIN, false);
                    whisker(
                        &p,
                        wr.translate(vec2(0.0, 24.0)),
                        axis,
                        0.2,
                        0.12,
                        MUTED,
                        true,
                    );
                    whisker(
                        &p,
                        wr.translate(vec2(0.0, 48.0)),
                        axis,
                        0.1,
                        0.01,
                        WIN,
                        false,
                    );
                    whisker(
                        &p,
                        wr.translate(vec2(0.0, 72.0)),
                        axis,
                        -20.0,
                        0.1,
                        LOSS,
                        false,
                    );
                    whisker(
                        &p,
                        wr.translate(vec2(0.0, 96.0)),
                        axis,
                        30.0,
                        0.1,
                        WIN,
                        false,
                    );

                    let _ = row_hover(
                        ui,
                        Rect::from_min_size(pos2(10.0, 420.0), vec2(300.0, 36.0)),
                        "rh",
                    );
                    let _ = row_click(
                        ui,
                        Rect::from_min_size(pos2(10.0, 460.0), vec2(300.0, 36.0)),
                        "rc",
                    );
                    let inner_val = at(
                        ui,
                        Rect::from_min_size(pos2(10.0, 504.0), vec2(200.0, 40.0)),
                        |ui| {
                            ui.label("inside at");
                            42
                        },
                    );
                    assert_eq!(inner_val, 42);
                });
        });
        assert!(
            !out.shapes.is_empty(),
            "expected draw primitives to emit shapes"
        );
        out.textures_delta.clear();
    }
}
