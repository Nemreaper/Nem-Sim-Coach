//! Window state, the top bar, the right rail and page dispatch.
use crate::draw::*;
use crate::model::{self, CharData, Msg, RunData};
use crate::theme::*;
use eframe::egui::{self, Align2, Color32, Frame, Rect, Stroke, StrokeKind, Ui, pos2, vec2};
use engine::items::SourceKind;
use engine::rank::{self, Focus, Origin, Report, Row};
use engine::simc_json::Tag;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};

pub const RAIL_W: f32 = 316.0;
pub const TOP_H: f32 = 60.0;
pub const PAD: f32 = 20.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tab {
    Overview,
    Upgrades,
    Farm,
    Talents,
    Runs,
}

impl Tab {
    pub const ALL: [Tab; 5] = [
        Tab::Overview,
        Tab::Upgrades,
        Tab::Farm,
        Tab::Talents,
        Tab::Runs,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Tab::Overview => "Overview",
            Tab::Upgrades => "Upgrades",
            Tab::Farm => "Farm Targets",
            Tab::Talents => "Talents",
            Tab::Runs => "Runs",
        }
    }
    pub fn parse(s: &str) -> Option<Tab> {
        Tab::ALL.into_iter().find(|t| {
            t.label()
                .replace(' ', "")
                .eq_ignore_ascii_case(&s.replace(' ', ""))
        })
    }
}

#[derive(Default, Clone)]
pub struct Args {
    pub root: Option<PathBuf>,
    pub shot: Option<PathBuf>,
    pub tab: Option<String>,
    pub character: Option<String>,
    pub run: Option<String>,
    pub focus: Option<String>,
    pub size: Option<(f32, f32)>,
}

struct Shot {
    path: PathBuf,
    requested: bool,
    done: Arc<Mutex<bool>>,
}

pub struct App {
    rx: Option<Receiver<Msg>>,
    pub chars: Vec<CharData>,
    pub loaded: bool,
    pub raidbots: bool,
    pub status: String,
    pub root: Option<PathBuf>,
    pub char_idx: usize,
    pub gear_sel: HashMap<String, String>,
    pub talent_sel: HashMap<String, String>,
    pub tab: Tab,
    pub focus: Focus,
    pub slot_filter: Option<String>,
    pub source_filter: Option<&'static str>,
    pub targets: HashMap<(String, String), BTreeSet<u32>>,
    pub expanded: Option<String>,
    toast: Option<(String, f64)>,
    shot: Option<Shot>,
    frames: u64,
    args: Args,
    applied_args: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext, args: Args) -> App {
        install(&cc.egui_ctx);
        let root = model::find_root(args.root.clone());
        let rx = root.clone().map(|r| model::start(r, cc.egui_ctx.clone()));
        let focus = match args.focus.as_deref() {
            Some("raid") => Focus::Raid,
            Some("both") => Focus::Both,
            _ => Focus::MPlus,
        };
        App {
            rx,
            chars: Vec::new(),
            loaded: false,
            raidbots: false,
            status: String::new(),
            root,
            char_idx: 0,
            gear_sel: HashMap::new(),
            talent_sel: HashMap::new(),
            tab: args
                .tab
                .as_deref()
                .and_then(Tab::parse)
                .unwrap_or(Tab::Overview),
            focus,
            slot_filter: None,
            source_filter: None,
            targets: HashMap::new(),
            expanded: None,
            toast: None,
            shot: args.shot.clone().map(|path| Shot {
                path,
                requested: false,
                done: Arc::new(Mutex::new(false)),
            }),
            frames: 0,
            args,
            applied_args: false,
        }
    }

    fn poll(&mut self) {
        let Some(rx) = &self.rx else { return };
        while let Ok(m) = rx.try_recv() {
            match m {
                Msg::Snapshot(s) => {
                    self.chars = s.chars;
                    self.raidbots = s.raidbots;
                    self.loaded = true;
                    let f = self.focus;
                    for c in &mut self.chars {
                        for r in &mut c.runs {
                            rank::refocus(&mut r.report, f);
                        }
                    }
                    self.char_idx = self.char_idx.min(self.chars.len().saturating_sub(1));
                }
                Msg::Status(s) => self.status = s,
            }
        }
        if self.loaded && !self.applied_args {
            self.applied_args = true;
            if let Some(c) = &self.args.character
                && let Some(i) = self.chars.iter().position(|x| x.key.contains(c.as_str()))
            {
                self.char_idx = i;
            }
            if let (Some(r), Some(ch)) = (self.args.run.clone(), self.cur()) {
                let key = ch.key.clone();
                self.gear_sel.insert(key, r);
            }
        }
    }

    pub fn set_focus(&mut self, f: Focus) {
        self.focus = f;
        for c in &mut self.chars {
            for r in &mut c.runs {
                rank::refocus(&mut r.report, f);
            }
        }
    }

    pub fn cur(&self) -> Option<&CharData> {
        self.chars.get(self.char_idx)
    }

    pub fn gear(&self) -> Option<&RunData> {
        let ch = self.cur()?;
        self.gear_sel
            .get(&ch.key)
            .and_then(|id| ch.find(id))
            .or_else(|| ch.default_gear())
    }

    pub fn talents(&self) -> Option<&RunData> {
        let ch = self.cur()?;
        self.talent_sel
            .get(&ch.key)
            .and_then(|id| ch.find(id))
            .or_else(|| ch.latest_talents())
    }

    /// Item ids chosen as KeystoneLoot targets for the active gear run.
    pub fn target_ids(&mut self) -> BTreeSet<u32> {
        let Some((key, rep)) = self.gear().map(|g| {
            (
                (self.chars[self.char_idx].key.clone(), g.run.id.clone()),
                &g.report,
            )
        }) else {
            return BTreeSet::new();
        };
        if let Some(t) = self.targets.get(&key) {
            return t.clone();
        }
        let ids: BTreeSet<u32> = rank::default_targets(rep)
            .into_iter()
            .filter_map(|i| rep.rows[i].item_id)
            .collect();
        self.targets.insert(key, ids.clone());
        ids
    }

    pub fn toggle_target(&mut self, id: u32) {
        let _ = self.target_ids();
        let Some(g) = self.gear() else { return };
        let key = (self.chars[self.char_idx].key.clone(), g.run.id.clone());
        let set = self.targets.entry(key).or_default();
        if !set.remove(&id) {
            set.insert(id);
        }
    }

    pub fn ksl(&mut self) -> Result<(String, usize), String> {
        let ids = self.target_ids();
        let rep = &self.gear().ok_or("no gear run")?.report;
        let idx = target_rows(rep, &ids);
        let n = idx.len();
        rank::ksl_string(rep, &idx).map(|s| (s, n))
    }

    pub fn toast(&mut self, ui: &Ui, text: String) {
        self.toast = Some((text, ui.input(|i| i.time)));
    }
}

/// Row indexes of the chosen items, one per item id.
pub fn target_rows(rep: &Report, ids: &BTreeSet<u32>) -> Vec<usize> {
    let mut seen = BTreeSet::new();
    rep.rows
        .iter()
        .enumerate()
        .filter(|(_, r)| r.items.len() == 1 && r.item_id.is_some_and(|id| ids.contains(&id)))
        .filter(|(_, r)| seen.insert(r.item_id))
        .map(|(i, _)| i)
        .collect()
}

/// Stage columns to show: 1T, then 5T (or 8T), then the M+ stage.
pub fn cols(rep: &Report) -> Vec<Tag> {
    let has = |t| rep.baselines.contains_key(&t);
    let mut v = Vec::new();
    if has(Tag::T1) {
        v.push(Tag::T1);
    }
    if has(Tag::T5) {
        v.push(Tag::T5);
    } else if has(Tag::T8) {
        v.push(Tag::T8);
    }
    if has(Tag::Route) {
        v.push(Tag::Route);
    } else if has(Tag::Slice) {
        v.push(Tag::Slice);
    }
    v
}

/// The stage the current focus ranks by, for the whisker column.
pub fn focus_tag(rep: &Report, focus: Focus) -> Option<Tag> {
    let c = cols(rep);
    match focus {
        Focus::Raid => c.iter().copied().find(|t| *t == Tag::T1),
        _ => c
            .iter()
            .copied()
            .rev()
            .find(|t| t.is_mplus() || *t == Tag::T5 || *t == Tag::T8),
    }
    .or_else(|| c.last().copied())
}

/// Tag pill text and color for a row.
pub fn row_tag(r: &Row) -> (&'static str, Color32, bool) {
    if r.noise() {
        return ("WITHIN NOISE", MUTED, true);
    }
    if r.score.is_some_and(|s| s.pct < 0.0) {
        return ("LOSS", LOSS, false);
    }
    match r.origin {
        Origin::Owned => ("IN BAGS", INFO, false),
        Origin::Drop => match r.info.as_ref().map(|i| i.kind) {
            Some(SourceKind::Raid) => ("RAID", GOLD, false),
            Some(SourceKind::Delves) => ("DELVES", INK2, false),
            _ => ("DROP", INK2, false),
        },
        Origin::Catalyst => ("CATALYST", INFO, false),
        Origin::Tier => ("TIER", GOLD, false),
        Origin::Upgrade => ("UPGRADE", WIN, false),
        Origin::Combo => ("COMBO", INK2, false),
        Origin::Talent => ("TALENTS", INK2, false),
        Origin::Other => ("OTHER", MUTED, false),
    }
}

/// Class color from SimC's spec text, e.g. "Subtlety Rogue".
pub fn spec_color(spec: &str) -> Color32 {
    for c in [
        "Death Knight",
        "Demon Hunter",
        "Hunter",
        "Rogue",
        "Shaman",
        "Druid",
        "Warlock",
        "Mage",
        "Priest",
        "Monk",
        "Paladin",
        "Warrior",
        "Evoker",
    ] {
        if spec.ends_with(c) {
            return class_color(c);
        }
    }
    INK
}

/// `2026-12-06` from a file time.
pub fn ymd(t: std::time::SystemTime) -> String {
    let secs = t
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y}-{m:02}-{d:02}")
}

impl eframe::App for App {
    fn clear_color(&self, _v: &egui::Visuals) -> [f32; 4] {
        BG.to_normalized_gamma_f32()
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let native = ctx.content_rect().size() * ctx.zoom_factor();
        let zoom = (native.x / 2560.0).min(native.y / 1440.0).clamp(1.0, 1.5);
        if (zoom - ctx.zoom_factor()).abs() > 0.02 {
            ctx.set_zoom_factor(zoom);
        }
        self.poll();
        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG))
            .show(ui, |ui| {
                let full = ui.max_rect();
                let rail = Rect::from_min_max(pos2(full.right() - RAIL_W, full.top()), full.right_bottom());
                let main = Rect::from_min_max(full.min, pos2(rail.left(), full.bottom()));
                at(ui, rail, |ui| self.rail(ui, rail));
                let top = Rect::from_min_size(main.min, vec2(main.width(), TOP_H));
                at(ui, top, |ui| self.top_bar(ui, top));
                let body = Rect::from_min_max(
                    pos2(main.left() + PAD, top.bottom()),
                    pos2(main.right() - PAD, main.bottom() - PAD),
                );
                at(ui, body, |ui| {
                    if self.root.is_none() {
                        empty(ui, body, "Simming folder not found", "Start the app from inside the simming folder, place shared/raidbots in your app data folder, or pass --root <folder>.");
                    } else if !self.loaded {
                        empty(ui, body, "Reading sim results…", "");
                    } else if self.chars.is_empty() {
                        empty(ui, body, "No sim results yet", "Run a sim so that <class>/<character>/sims/out/ holds SimC JSON files, then they appear here.");
                    } else {
                        match self.tab {
                            Tab::Overview => crate::views::overview(self, ui, body),
                            Tab::Upgrades => crate::views::upgrades(self, ui, body),
                            Tab::Farm => crate::views::farm(self, ui, body),
                            Tab::Talents => crate::views::talents(self, ui, body),
                            Tab::Runs => crate::views::runs(self, ui, body),
                        }
                    }
                });
                self.draw_toast(ui, main);
            });
        self.frames += 1;
        self.screenshot(&ctx);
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
    body(14.5)
}

impl App {
    fn top_bar(&mut self, ui: &mut Ui, r: Rect) {
        let p = ui.painter().clone();
        let mut x = r.left() + PAD;
        let y0 = r.top() + 14.0;
        for t in Tab::ALL {
            let w = tab_width(&p, t.label());
            let tr = Rect::from_min_size(pos2(x, y0), vec2(w, 34.0));
            if tab(ui, tr, t.label(), self.tab == t, t.label()).clicked() {
                self.tab = t;
            }
            x += w + 2.0;
        }
        let items = ["M+", "Raid", "Both"];
        let sw = segmented_width(&p, &items).max(148.0);
        let sr = Rect::from_min_size(pos2(r.right() - PAD - sw, y0 + 3.0), vec2(sw, 28.0));
        let on = match self.focus {
            Focus::MPlus => 0,
            Focus::Raid => 1,
            Focus::Both => 2,
        };
        if let Some(i) = segmented(ui, sr, &items, on, "focus") {
            self.set_focus([Focus::MPlus, Focus::Raid, Focus::Both][i]);
        }
        let lr = text_at(
            &p,
            pos2(sr.left() - 12.0, sr.center().y),
            Align2::RIGHT_CENTER,
            "RANK BY",
            semi(12.0),
            INK2,
            90.0,
        );
        let _ = lr;
    }

    fn rail(&mut self, ui: &mut Ui, r: Rect) {
        let p = ui.painter().clone();
        p.rect_filled(r, 0.0, RAIL);
        p.line_segment([r.left_top(), r.left_bottom()], Stroke::new(1.0, BORDER));
        let x = r.left() + 20.0;
        let w = r.width() - 40.0;
        let right = r.right() - 20.0;
        // Brand row.
        mark(&p, pos2(x + 11.0, r.top() + 29.0), 11.0);
        p.galley(
            pos2(x + 30.0, r.top() + 20.0),
            p.layout_job(job("SIM COACH", display(15.0), INK, 2.2)),
            INK,
        );
        text_at(
            &p,
            pos2(right, r.top() + 29.0),
            Align2::RIGHT_CENTER,
            env!("CARGO_PKG_VERSION"),
            mono(11.5),
            MUTED,
            80.0,
        );
        let mut y = r.top() + 58.0;
        p.line_segment(
            [pos2(r.left(), y), pos2(r.right(), y)],
            Stroke::new(1.0, BORDER),
        );
        if self.cur().is_none() {
            return;
        }
        // Character.
        y += 14.0;
        let (name, spec) = {
            let c = self.cur().unwrap();
            (c.name(), c.spec())
        };
        let ilvl = self.gear().map(|g| g.report.ilevel).unwrap_or(0.0);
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
        if self.chars.len() > 1 {
            let mut cx = x;
            let names: Vec<String> = self.chars.iter().map(|c| c.name()).collect();
            for (i, n) in names.iter().enumerate() {
                let g = p.layout_no_wrap(n.clone(), semi(12.0), INK2);
                let cr = Rect::from_min_size(pos2(cx, y), vec2(g.size().x + 16.0, 22.0));
                let on = i == self.char_idx;
                let resp = ui
                    .interact(cr, ui.scope_id().with(("char", i)), egui::Sense::click())
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                p.rect_filled(cr, 3.0, if on { SURFACE2 } else { WELL });
                p.rect_stroke(
                    cr,
                    3.0,
                    Stroke::new(1.0, if on { BORDER_HI } else { BORDER }),
                    StrokeKind::Inside,
                );
                p.text(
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
                );
                if resp.clicked() {
                    self.char_idx = i;
                    self.expanded = None;
                    self.slot_filter = None;
                }
                cx = cr.right() + 6.0;
            }
            y += 32.0;
        }
        // Baselines of the active gear run.
        y += 4.0;
        if let Some(g) = self.gear() {
            for (t, b) in &g.report.baselines {
                text_at(
                    &p,
                    pos2(x, y + 9.0),
                    Align2::LEFT_CENTER,
                    t.long(),
                    body(14.0),
                    INK2,
                    120.0,
                );
                let e = text_at(
                    &p,
                    pos2(right, y + 9.0),
                    Align2::RIGHT_CENTER,
                    &format!("±{}", thousands(b.err)),
                    mono(11.5),
                    MUTED,
                    60.0,
                );
                text_at(
                    &p,
                    pos2(e.left() - 8.0, y + 9.0),
                    Align2::RIGHT_CENTER,
                    &thousands(b.mean),
                    monob(15.0),
                    INK,
                    120.0,
                );
                y += 24.0;
            }
        }
        y += 10.0;
        p.line_segment(
            [pos2(r.left(), y), pos2(r.right(), y)],
            Stroke::new(1.0, BORDER),
        );
        // KeystoneLoot box.
        y += 16.0;
        let ksl = self.ksl();
        let n_targets = ksl.as_ref().map(|k| k.1).unwrap_or(0);
        let box_r = Rect::from_min_size(pos2(x - 6.0, y), vec2(w + 12.0, 128.0));
        p.rect_filled(box_r, 5.0, ORANGE_BG);
        p.rect_stroke(
            box_r,
            5.0,
            Stroke::new(1.0, ORANGE.gamma_multiply(0.55)),
            StrokeKind::Inside,
        );
        p.galley(
            pos2(x + 8.0, y + 12.0),
            p.layout_job(job("KEYSTONELOOT", display(12.5), ORANGE, 1.6)),
            ORANGE,
        );
        text_at(
            &p,
            pos2(box_r.right() - 14.0, y + 20.0),
            Align2::RIGHT_CENTER,
            &format!(
                "{n_targets} target{}",
                if n_targets == 1 { "" } else { "s" }
            ),
            body(13.0),
            INK2,
            100.0,
        );
        let btn = Rect::from_min_size(pos2(x + 8.0, y + 38.0), vec2(w - 4.0, 44.0));
        let enabled = ksl.is_ok();
        let resp = ui
            .interact(btn, ui.scope_id().with("copy-ksl"), egui::Sense::click())
            .on_hover_cursor(if enabled {
                egui::CursorIcon::PointingHand
            } else {
                egui::CursorIcon::NotAllowed
            });
        let fill = if !enabled {
            SURFACE2
        } else if resp.hovered() {
            ORANGE_HI
        } else {
            ORANGE
        };
        p.rect_filled(btn, 4.0, fill);
        p.galley(
            btn.center() - vec2(0.0, 0.0) - {
                let g = p.layout_job(job(
                    if enabled { "COPY STRING" } else { "NO TARGETS" },
                    display(14.5),
                    BG,
                    1.8,
                ));
                g.size() / 2.0
            },
            p.layout_job(job(
                if enabled { "COPY STRING" } else { "NO TARGETS" },
                display(14.5),
                if enabled { BG } else { MUTED },
                1.8,
            )),
            BG,
        );
        let preview = match &ksl {
            Ok((s, _)) => s.clone(),
            Err(e) => e.clone(),
        };
        text_at(
            &p,
            pos2(x + 8.0, y + 104.0),
            Align2::LEFT_CENTER,
            &preview,
            mono(11.5),
            INK2,
            w - 4.0,
        );
        if resp.clicked()
            && let Ok((s, n)) = ksl
        {
            ui.ctx().copy_text(s);
            self.toast(ui, format!("Copied KeystoneLoot string with {n} items"));
        }
        y = box_r.bottom() + 18.0;
        p.line_segment(
            [pos2(r.left(), y), pos2(r.right(), y)],
            Stroke::new(1.0, BORDER),
        );
        // Talents verdict.
        y += 16.0;
        heading(&p, pos2(x, y), "TALENTS", ORANGE);
        y += 26.0;
        let (verdict, detail) = talent_verdict(self.talents().map(|t| &t.report));
        text_at(
            &p,
            pos2(x, y),
            Align2::LEFT_TOP,
            &verdict,
            semi(14.5),
            INK,
            w,
        );
        y += 22.0;
        let h = paragraph(&p, pos2(x, y), w, &[(&detail, body(13.5), INK2)]);
        y += h + 16.0;
        p.line_segment(
            [pos2(r.left(), y), pos2(r.right(), y)],
            Stroke::new(1.0, BORDER),
        );
        // Active run.
        y += 16.0;
        heading(&p, pos2(x, y), "ACTIVE RUN", ORANGE);
        y += 26.0;
        if let Some(g) = self.gear() {
            let line = format!("{} · {} · {} sets", g.run.id, ymd(g.run.modified), g.sets());
            text_at(&p, pos2(x, y), Align2::LEFT_TOP, &line, semi(14.0), INK, w);
            y += 26.0;
            for t in Tag::ALL {
                let present = g.run.stages.contains_key(&t);
                if !present {
                    continue;
                }
                text_at(
                    &p,
                    pos2(x, y),
                    Align2::LEFT_TOP,
                    t.long(),
                    body(14.0),
                    INK2,
                    w,
                );
                text_at(
                    &p,
                    pos2(right, y),
                    Align2::RIGHT_TOP,
                    "done",
                    semi(13.5),
                    WIN,
                    60.0,
                );
                y += 24.0;
            }
            for e in &g.report.stage_errors {
                let h = paragraph(&p, pos2(x, y), w, &[(e, body(12.5), LOSS)]);
                y += h + 4.0;
            }
        }
        // Footer.
        let note = if !self.status.is_empty() {
            self.status.clone()
        } else if self.raidbots {
            "Item names and sources from Raidbots data and candidates.json.".to_string()
        } else {
            "Item names from candidates.json.".to_string()
        };
        let fy = r.bottom() - 16.0;
        let g = {
            let mut j = egui::text::LayoutJob::single_section(
                note,
                egui::TextFormat {
                    font_id: body(12.0),
                    color: MUTED,
                    ..Default::default()
                },
            );
            j.wrap.max_width = w;
            p.layout_job(j)
        };
        if fy - g.size().y > y + 8.0 {
            p.galley(pos2(x, fy - g.size().y), g, MUTED);
        }
    }

    fn draw_toast(&mut self, ui: &mut Ui, main: Rect) {
        let now = ui.input(|i| i.time);
        let Some((t, at_t)) = &self.toast else { return };
        if now - at_t > 2.2 {
            self.toast = None;
            return;
        }
        let p = ui.painter();
        let g = p.layout_no_wrap(t.clone(), semi(14.0), INK);
        let r = Rect::from_center_size(
            pos2(main.center().x, main.bottom() - 40.0),
            g.size() + vec2(28.0, 16.0),
        );
        p.rect_filled(r, 5.0, SURFACE2);
        p.rect_stroke(r, 5.0, Stroke::new(1.0, WIN_BORDER), StrokeKind::Inside);
        p.galley(r.center() - g.size() / 2.0, g, INK);
        ui.ctx().request_repaint();
    }

    fn screenshot(&mut self, ctx: &egui::Context) {
        let Some(s) = &mut self.shot else { return };
        let ready = self.loaded && (self.raidbots || self.frames > 900) && self.frames > 20;
        if ready && !s.requested {
            s.requested = true;
            let path = s.path.clone();
            let done = s.done.clone();
            let c2 = ctx.clone();
            ctx.request_screenshot(move |img| {
                save_png(&path, &img);
                *done.lock().unwrap() = true;
                c2.request_repaint();
            });
        }
        if *s.done.lock().unwrap() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        ctx.request_repaint();
    }
}

/// One-line talent verdict and its detail sentence.
pub fn talent_verdict(rep: Option<&Report>) -> (String, String) {
    let Some(rep) = rep else {
        return (
            "No talent sim yet".into(),
            "Sim your saved loadouts as profilesets to compare them here.".into(),
        );
    };
    if let Some(b) = rank::best_talents(rep) {
        let s = b.score.unwrap();
        return (
            format!("Switch to {}", b.title),
            format!(
                "{} for {} focus against your current build. Copy it on the Talents page.",
                gain_text(s.pct),
                rep.focus.label()
            ),
        );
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
