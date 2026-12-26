//! Joins stage results with profileset definitions and item data, scores every profileset for
//! a content focus, tags noise, and derives the verdicts the window shows.
use crate::items::{ItemDb, ItemInfo, SourceKind, from_source_fields};
use crate::ksl::{self, KslItem};
use crate::runs::{MetaEntry, Run, read_meta};
use crate::simc_input::{ItemSpec, ProfilesetDef, parse_item_line, parse_profilesets};
use crate::simc_json::{SetOverrides, Stage, Tag, read_stage};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// A gain is real only when it is at least this many combined standard errors from zero.
pub const NOISE_SIGMAS: f64 = 2.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Focus {
    #[default]
    MPlus,
    Raid,
    Both,
}

impl Focus {
    pub fn label(self) -> &'static str {
        match self {
            Focus::MPlus => "M+",
            Focus::Raid => "Raid",
            Focus::Both => "Both",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Delta {
    /// Gain in percent of the baseline.
    pub pct: f64,
    /// One combined standard error, in percent.
    pub err: f64,
    /// Gain in DPS.
    pub dps: f64,
}

impl Delta {
    pub fn noise(&self) -> bool {
        !self.pct.is_finite()
            || !self.err.is_finite()
            || self.err < 0.0
            || self.pct.abs() < NOISE_SIGMAS * self.err
    }
    pub fn real_gain(&self) -> bool {
        !self.noise() && self.pct > 0.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// Already in bags or the vault.
    Owned,
    Drop,
    Catalyst,
    Upgrade,
    /// Several items changed at once.
    Combo,
    Talent,
    /// Tier set piece.
    Tier,
    Other,
}

impl Origin {
    pub fn label(self) -> &'static str {
        match self {
            Origin::Owned => "IN BAGS",
            Origin::Drop => "DROP",
            Origin::Catalyst => "CATALYST",
            Origin::Upgrade => "UPGRADE",
            Origin::Combo => "COMBO",
            Origin::Talent => "TALENTS",
            Origin::Tier => "TIER",
            Origin::Other => "OTHER",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Row {
    pub name: String,
    pub title: String,
    pub subtitle: String,
    pub slot: Option<String>,
    pub items: Vec<ItemSpec>,
    pub info: Option<ItemInfo>,
    pub origin: Origin,
    pub talents: Option<String>,
    pub deltas: BTreeMap<Tag, Delta>,
    pub score: Option<Delta>,
    /// False when the profileset has no definition or meta entry.
    pub mapped: bool,
    /// Name of the equipped item this row replaces, for single-item rows.
    pub replaces: Option<String>,
    /// The item to farm: the meta id (the base item for Catalyst rows), else the single
    /// item simmed. None for combos, talents and other rows.
    pub item_id: Option<u32>,
}

impl Row {
    pub fn noise(&self) -> bool {
        self.score.is_none_or(|s| s.noise())
    }
    pub fn real_gain(&self) -> bool {
        self.score.is_some_and(|s| s.real_gain())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunKind {
    Gear,
    Talents,
    Baseline,
}

#[derive(Clone, Debug)]
pub struct Baseline {
    pub mean: f64,
    pub err: f64,
}

#[derive(Clone, Debug)]
pub struct Report {
    pub run_id: String,
    pub kind: RunKind,
    pub player: String,
    pub spec: String,
    pub talents: String,
    pub ilevel: f64,
    pub baselines: BTreeMap<Tag, Baseline>,
    pub scale_factors: BTreeMap<Tag, BTreeMap<String, f64>>,
    pub equipped: Vec<(String, String)>,
    pub rows: Vec<Row>,
    pub focus: Focus,
    pub stage_errors: Vec<String>,
}

impl Report {
    /// Returns `(stage_label, sorted_weights)` for the active content focus when scale factors exist.
    pub fn focus_scale_factors(&self) -> Option<(String, Vec<(String, f64)>)> {
        if self.scale_factors.is_empty() {
            return None;
        }
        let sort_map = |m: &BTreeMap<String, f64>| -> Vec<(String, f64)> {
            let mut v: Vec<(String, f64)> = m
                .iter()
                .filter(|(k, val)| {
                    val.is_finite()
                        && **val > 0.0
                        && !matches!(k.to_ascii_lowercase().as_str(), "dps" | "dpse")
                })
                .map(|(k, val)| (k.clone(), *val))
                .collect();
            v.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            v
        };
        let pick_tag = |f: Focus| {
            focus_tags(f)
                .iter()
                .copied()
                .find(|t| self.scale_factors.contains_key(t))
        };
        let (label, weights) = match self.focus {
            Focus::Both => match (pick_tag(Focus::MPlus), pick_tag(Focus::Raid)) {
                (Some(m_tag), Some(r_tag)) if m_tag != r_tag => {
                    let m_map = &self.scale_factors[&m_tag];
                    let r_map = &self.scale_factors[&r_tag];
                    let mut avg: BTreeMap<String, f64> = BTreeMap::new();
                    for (k, &mv) in m_map {
                        if let Some(&rv) = r_map.get(k) {
                            avg.insert(k.clone(), (mv + rv) / 2.0);
                        } else {
                            avg.insert(k.clone(), mv);
                        }
                    }
                    for (k, &rv) in r_map {
                        avg.entry(k.clone()).or_insert(rv);
                    }
                    (
                        format!("{} + {}", m_tag.short(), r_tag.short()),
                        sort_map(&avg),
                    )
                }
                (Some(t), _) | (_, Some(t)) => {
                    (t.long().to_string(), sort_map(&self.scale_factors[&t]))
                }
                (None, None) => {
                    let (t, m) = self.scale_factors.iter().next()?;
                    (t.long().to_string(), sort_map(m))
                }
            },
            f => {
                let tag = pick_tag(f).or_else(|| self.scale_factors.keys().next().copied())?;
                (tag.long().to_string(), sort_map(&self.scale_factors[&tag]))
            }
        };
        (!weights.is_empty()).then_some((label, weights))
    }
}

#[derive(Clone, Debug)]
pub struct FarmSource {
    pub name: String,
    pub kind: SourceKind,
    /// Items with a real gain.
    pub upgrades: usize,
    pub noise: usize,
    pub best: f64,
    /// Sum of the best real gain per slot group.
    pub sum: f64,
    /// Indexes into `Report::rows`, best first.
    pub rows: Vec<usize>,
}

/// The stage a focus reads, in order of preference.
pub fn focus_tags(focus: Focus) -> &'static [Tag] {
    match focus {
        Focus::MPlus => &[Tag::Route, Tag::Slice, Tag::T5, Tag::T8, Tag::T3, Tag::T2],
        Focus::Raid => &[Tag::T1, Tag::T2, Tag::T3],
        Focus::Both => &[],
    }
}

/// Stage(s) chosen once per report from its baselines to score every row consistently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RankingStages {
    None,
    Single(Tag),
    /// Two distinct stages (M+ and Raid) that must both be present to score a row.
    Both(Tag, Tag),
}

/// Resolves the stage(s) a report ranks by under `focus` from `baselines`.
/// In `Focus::Both`, when M+ and Raid pick the same stage (e.g. a 2T-only or 3T-only report),
/// returns `Single(tag)` so the error is never divided by `sqrt(2)`.
pub fn ranking_stages(baselines: &BTreeMap<Tag, Baseline>, focus: Focus) -> RankingStages {
    let pick = |f: Focus| {
        focus_tags(f)
            .iter()
            .copied()
            .find(|t| baselines.contains_key(t))
    };
    match focus {
        Focus::Both => match (pick(Focus::MPlus), pick(Focus::Raid)) {
            (Some(m), Some(r)) if m != r => RankingStages::Both(m, r),
            (Some(t), _) | (_, Some(t)) => RankingStages::Single(t),
            (None, None) => baselines
                .keys()
                .next()
                .copied()
                .map(RankingStages::Single)
                .unwrap_or(RankingStages::None),
        },
        f => pick(f)
            .or_else(|| baselines.keys().next().copied())
            .map(RankingStages::Single)
            .unwrap_or(RankingStages::None),
    }
}

/// The primary fight-style stage `score_with_stages()` selects for `report` under `focus`.
pub fn ranking_tag(report: &Report, focus: Focus) -> Option<Tag> {
    match ranking_stages(&report.baselines, focus) {
        RankingStages::Single(t) => Some(t),
        RankingStages::Both(m, _) => Some(m),
        RankingStages::None => None,
    }
}

/// Scores a row strictly against the report-selected `RankingStages`.
/// Rows missing a required stage receive `None` rather than falling back to a different style.
pub fn score_with_stages(deltas: &BTreeMap<Tag, Delta>, stages: RankingStages) -> Option<Delta> {
    match stages {
        RankingStages::None => None,
        RankingStages::Single(t) => deltas.get(&t).copied(),
        RankingStages::Both(m, r) => {
            if m == r {
                return deltas.get(&m).copied();
            }
            let a = deltas.get(&m).copied()?;
            let b = deltas.get(&r).copied()?;
            Some(Delta {
                pct: (a.pct + b.pct) / 2.0,
                err: (a.err * a.err + b.err * b.err).sqrt() / 2.0,
                dps: (a.dps + b.dps) / 2.0,
            })
        }
    }
}

pub fn score(deltas: &BTreeMap<Tag, Delta>, focus: Focus) -> Option<Delta> {
    let pick_tag = |f: Focus| {
        focus_tags(f)
            .iter()
            .copied()
            .find(|t| deltas.contains_key(t))
    };
    let stages = match focus {
        Focus::Both => match (pick_tag(Focus::MPlus), pick_tag(Focus::Raid)) {
            (Some(m), Some(r)) if m != r => RankingStages::Both(m, r),
            (Some(t), _) | (_, Some(t)) => RankingStages::Single(t),
            (None, None) => deltas
                .keys()
                .next()
                .copied()
                .map(RankingStages::Single)
                .unwrap_or(RankingStages::None),
        },
        f => pick_tag(f)
            .or_else(|| deltas.keys().next().copied())
            .map(RankingStages::Single)
            .unwrap_or(RankingStages::None),
    };
    score_with_stages(deltas, stages)
}

/// Profileset definitions found in `.simc` files of one folder.
#[derive(Default)]
pub struct Inputs {
    files: Vec<(PathBuf, HashMap<String, ProfilesetDef>)>,
}

impl Inputs {
    pub fn load(dir: &Path) -> Inputs {
        Self::load_checked(dir).0
    }

    /// Loads all `.simc` files in `dir`, also returning `true` if any `.simc` file failed to read
    /// so callers can avoid caching a transient read failure.
    pub fn load_checked(dir: &Path) -> (Inputs, bool) {
        let mut files = Vec::new();
        let mut had_error = false;
        match std::fs::read_dir(dir) {
            Ok(rd) => {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.extension().and_then(|x| x.to_str()) != Some("simc") {
                        continue;
                    }
                    let text = match std::fs::read_to_string(&p) {
                        Ok(t) => t,
                        Err(_) => {
                            had_error = true;
                            continue;
                        }
                    };
                    let defs: HashMap<_, _> = parse_profilesets(&text)
                        .into_iter()
                        .map(|d| (d.name.clone(), d))
                        .collect();
                    if !defs.is_empty() {
                        files.push((p, defs));
                    }
                }
            }
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                had_error = true;
            }
            Err(_) => {}
        }
        files.sort_by(|a, b| a.0.cmp(&b.0));
        (Inputs { files }, had_error)
    }

    /// The definitions of the `.simc` file whose stem matches `run_id` exactly.
    pub fn exact_for_run(&self, run_id: &str) -> Option<&HashMap<String, ProfilesetDef>> {
        if run_id.is_empty() {
            return None;
        }
        self.files
            .iter()
            .find(|(p, _)| p.file_stem().and_then(|s| s.to_str()) == Some(run_id))
            .map(|(_, defs)| defs)
    }

    /// The definitions of the file whose stem matches `run_id`, falling back to `best_for`.
    pub fn best_for_run(
        &self,
        run_id: &str,
        names: &[&str],
    ) -> Option<&HashMap<String, ProfilesetDef>> {
        self.exact_for_run(run_id).or_else(|| self.best_for(names))
    }

    /// Returns a fallback `.simc` file ONLY if it covers every profileset in `names` and no
    /// other `.simc` file in the folder also has full coverage (never guesses on partial or tied matches).
    pub fn best_for(&self, names: &[&str]) -> Option<&HashMap<String, ProfilesetDef>> {
        if names.is_empty() {
            return None;
        }
        let mut matched: Option<&HashMap<String, ProfilesetDef>> = None;
        for (_, defs) in &self.files {
            if names.iter().all(|n| defs.contains_key(*n)) {
                if matched.is_some() {
                    return None;
                }
                matched = Some(defs);
            }
        }
        matched
    }
}

/// `C_trinket1_Lightspire_Core` -> `Lightspire Core`; `bag_head_Miststalker334` -> `Miststalker334`.
pub fn pretty_name(name: &str) -> String {
    let mut parts: Vec<&str> = name.split('_').collect();
    if parts.len() > 1
        && matches!(
            parts[0].to_lowercase().as_str(),
            "tal" | "talents" | "combo"
        )
    {
        parts.remove(0);
    }
    let slot_at = parts.iter().position(|p| {
        crate::simc_input::is_slot(p)
            || matches!(
                *p,
                "finger" | "trinket" | "f1" | "f2" | "t1" | "t2" | "mh" | "oh" | "wrist" | "back"
            )
    });
    let rest = match slot_at {
        Some(i) if i + 1 < parts.len() && i <= 1 => &parts[i + 1..],
        _ => &parts[..],
    };
    rest.join(" ")
}

fn title_case_token(s: &str) -> String {
    s.split('_')
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut c = w.chars();
            c.next()
                .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

use crate::wow::{slot_group, slot_label};

/// Section headers in `.simc` files ("Stage C: ...", rules) are not row titles.
fn is_row_label(l: &str) -> bool {
    let low = l.to_lowercase();
    l.len() <= 60 && !low.starts_with("stage") && !l.contains("===") && !l.contains("---")
}

fn origin_from_meta(m: &MetaEntry) -> Origin {
    if m.kind == "combo" {
        return Origin::Combo;
    }
    if m.owned {
        return Origin::Owned;
    }
    match m.kind.as_str() {
        "catalyst" => Origin::Catalyst,
        "upgrade" => Origin::Upgrade,
        "owned" | "bag" | "bags" => Origin::Owned,
        _ => Origin::Drop,
    }
}

fn def_from_overrides(name: &str, ovr: &SetOverrides) -> ProfilesetDef {
    let mut items = Vec::new();
    for g in &ovr.gear {
        if let Some(enc) = g.encoded_item.as_deref() {
            let line = if enc.starts_with(&g.slot) && enc.contains('=') {
                enc.to_string()
            } else {
                let tail = enc.split_once(',').map(|(_, t)| t).unwrap_or(enc);
                format!("{}=,{tail}", g.slot)
            };
            if let Some(mut spec) = parse_item_line(&line) {
                if spec.ilevel.is_none() {
                    spec.ilevel = g.item_level;
                }
                items.push(spec);
                continue;
            }
        }
        let mut raw = format!(",id={}", g.item_id);
        if let Some(ilvl) = g.item_level {
            raw.push_str(&format!(",ilevel={ilvl}"));
        }
        items.push(ItemSpec {
            slot: g.slot.clone(),
            id: g.item_id,
            ilevel: g.item_level,
            raw,
            ..Default::default()
        });
    }
    let mut other = ovr.other.clone();
    if let Some(r) = &ovr.race {
        other.push(format!("race={r}"));
    }
    ProfilesetDef {
        name: name.to_string(),
        label: None,
        items,
        talents: ovr.talents.clone(),
        other,
    }
}

pub struct Context<'a> {
    pub db: &'a ItemDb,
    pub inputs: &'a Inputs,
}

pub fn build(run: &Run, ctx: &Context, focus: Focus) -> Report {
    let mut stages: BTreeMap<Tag, Stage> = BTreeMap::new();
    let mut stage_errors = Vec::new();
    for (tag, path) in &run.stages {
        match read_stage(path) {
            Ok(s) => {
                stages.insert(*tag, s);
            }
            Err(e) => stage_errors.push(format!("{}: {e}", tag.long())),
        }
    }
    build_from_stages(run, &stages, &stage_errors, ctx, focus)
}

pub fn build_from_stages(
    run: &Run,
    stages: &BTreeMap<Tag, Stage>,
    stage_errors: &[String],
    ctx: &Context,
    focus: Focus,
) -> Report {
    let mut stage_errors = stage_errors.to_vec();
    let first = stages.values().next();
    let player = first.map(|s| s.player.clone()).unwrap_or_default();
    let spec = first.map(|s| s.spec.clone()).unwrap_or_default();
    let talents = first.map(|s| s.talents.clone()).unwrap_or_default();

    // Equipped gear from the baseline actor.
    let mut equipped = Vec::new();
    let mut equipped_by_slot: HashMap<String, String> = HashMap::new();
    let mut ilvls = Vec::new();
    if let Some(s) = first {
        for g in &s.gear {
            let tail = g.encoded.split_once(',').map(|(_, t)| t).unwrap_or("");
            let spec = parse_item_line(&format!("{}=,{tail}", g.slot));
            let name = spec
                .as_ref()
                .and_then(|i| ctx.db.get(i.id))
                .map(|i| i.name.clone())
                .unwrap_or_else(|| title_case_token(&g.name));
            let slot = crate::simc_input::norm_slot(&g.slot);
            if g.ilevel > 0 {
                ilvls.push(g.ilevel as f64);
            }
            equipped_by_slot.insert(slot.clone(), name.clone());
            equipped.push((slot, name));
        }
    }
    let ilevel = if ilvls.is_empty() {
        0.0
    } else {
        ilvls.iter().sum::<f64>() / ilvls.len() as f64
    };

    let baselines: BTreeMap<Tag, Baseline> = stages
        .iter()
        .map(|(t, s)| {
            (
                *t,
                Baseline {
                    mean: s.mean,
                    err: s.err,
                },
            )
        })
        .collect();
    for (tag, b) in &baselines {
        if !b.mean.is_finite() || b.mean <= 0.0 {
            stage_errors.push(format!("{}: invalid baseline DPS ({})", tag.long(), b.mean));
        }
    }
    let scale_factors: BTreeMap<Tag, BTreeMap<String, f64>> = stages
        .iter()
        .filter(|(_, s)| !s.scale_factors.is_empty())
        .map(|(t, s)| (*t, s.scale_factors.clone()))
        .collect();

    // Profileset names in first-seen order across stages.
    let mut names: Vec<String> = Vec::new();
    let mut results: HashMap<(Tag, String), (f64, f64)> = HashMap::new();
    let mut override_defs: HashMap<String, ProfilesetDef> = HashMap::new();
    for (tag, s) in stages {
        for r in &s.sets {
            if !names.contains(&r.name) {
                names.push(r.name.clone());
            }
            results.insert((*tag, r.name.clone()), (r.mean, r.err));
            if let Some(ovr) = &r.overrides {
                override_defs
                    .entry(r.name.clone())
                    .or_insert_with(|| def_from_overrides(&r.name, ovr));
            }
        }
    }

    let meta: HashMap<String, MetaEntry> = run
        .meta
        .as_ref()
        .and_then(|p| read_meta(p).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|m| (m.name.clone(), m))
        .collect();
    let name_refs: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
    let exact_defs = ctx.inputs.exact_for_run(&run.id);
    let fallback_defs = if exact_defs.is_none() {
        ctx.inputs.best_for(&name_refs)
    } else {
        None
    };
    let rank_stages = ranking_stages(&baselines, focus);

    let mut rows: Vec<Row> = names
        .iter()
        .map(|n| {
            let def = exact_defs
                .and_then(|d| d.get(n))
                .or_else(|| override_defs.get(n))
                .or_else(|| fallback_defs.and_then(|d| d.get(n)));
            let m = meta.get(n);
            let mut deltas = BTreeMap::new();
            for (tag, b) in &baselines {
                if !b.mean.is_finite() || b.mean <= 0.0 || !b.err.is_finite() {
                    continue;
                }
                if let Some((mean, err)) = results.get(&(*tag, n.clone())) {
                    if !mean.is_finite() || !err.is_finite() {
                        continue;
                    }
                    let pct = (mean - b.mean) / b.mean * 100.0;
                    let comb_err = (err * err + b.err * b.err).sqrt() / b.mean * 100.0;
                    let dps = mean - b.mean;
                    if pct.is_finite() && comb_err.is_finite() && dps.is_finite() {
                        deltas.insert(
                            *tag,
                            Delta {
                                pct,
                                err: comb_err,
                                dps,
                            },
                        );
                    }
                }
            }
            make_row(n, def, m, ctx.db, &equipped_by_slot, deltas, rank_stages)
        })
        .collect();
    disambiguate(&mut rows);
    sort_rows(&mut rows);

    let kind = if rows.is_empty() {
        RunKind::Baseline
    } else if rows.iter().filter(|r| r.origin == Origin::Talent).count() * 2 > rows.len() {
        RunKind::Talents
    } else {
        RunKind::Gear
    };

    Report {
        run_id: run.id.clone(),
        kind,
        player,
        spec,
        talents,
        ilevel,
        baselines,
        scale_factors,
        equipped,
        rows,
        focus,
        stage_errors,
    }
}

/// Human-readable differentiator when two rows still share a title and subtitle.
fn clean_disambiguator(name: &str, slot: Option<&str>) -> String {
    let slot_low = slot.unwrap_or("").to_lowercase();
    let slot_grp = slot_group(&slot_low);
    let mut parts: Vec<String> = Vec::new();
    for raw in name.split('_').filter(|p| !p.is_empty()) {
        let low = raw.to_lowercase();
        // Drop internal prefixes, slot tokens, and trailing 5+ digit bonus IDs.
        if matches!(low.as_str(), "c" | "bag" | "owned" | "drop" | "set") {
            continue;
        }
        if low == slot_low
            || low == slot_grp
            || crate::simc_input::is_slot(&low)
            || matches!(
                low.as_str(),
                "finger" | "trinket" | "f1" | "f2" | "t1" | "t2" | "mh" | "oh"
            )
        {
            continue;
        }
        if raw.len() >= 5 && raw.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if raw.len() == 3 && raw.chars().all(|c| c.is_ascii_digit()) {
            parts.push(format!("ilvl {raw}"));
            continue;
        }
        // Normalize ALL-CAPS or all-lower tokens to Title Case while keeping mixed case.
        let is_all_upper = raw.chars().all(|c| !c.is_alphabetic() || c.is_uppercase());
        let is_all_lower = raw.chars().all(|c| !c.is_alphabetic() || c.is_lowercase());
        if is_all_upper || is_all_lower {
            let mut chs = low.chars();
            let tc = chs
                .next()
                .map(|f| f.to_uppercase().collect::<String>() + chs.as_str())
                .unwrap_or_default();
            parts.push(tc);
        } else {
            parts.push(raw.to_string());
        }
    }
    if parts.is_empty() {
        pretty_name(name)
    } else {
        parts.join(" ")
    }
}

/// Rows that share a title and subtitle get a human-readable differentiator (ilvl first,
/// then cleaned profileset label) rather than raw snake_case IDs.
fn disambiguate(rows: &mut [Row]) {
    let mut count: HashMap<(String, String), usize> = HashMap::new();
    for r in rows.iter() {
        *count
            .entry((r.title.clone(), r.subtitle.clone()))
            .or_default() += 1;
    }
    // Pass 1: append `ilvl N` for colliding rows that have an explicit item level.
    for r in rows.iter_mut() {
        if count[&(r.title.clone(), r.subtitle.clone())] > 1
            && let Some(ilvl) = r.items.first().and_then(|i| i.ilevel)
        {
            let tag = format!("ilvl {ilvl}");
            if !r.subtitle.contains(&tag) {
                r.subtitle = if r.subtitle.is_empty() {
                    tag
                } else {
                    format!("{} · {tag}", r.subtitle)
                };
            }
        }
    }
    // Pass 2: if any group still collides (e.g., multiple catalyst bases at the same ilvl),
    // append a human-readable cleaned differentiator.
    let mut count2: HashMap<(String, String), usize> = HashMap::new();
    for r in rows.iter() {
        *count2
            .entry((r.title.clone(), r.subtitle.clone()))
            .or_default() += 1;
    }
    for r in rows.iter_mut() {
        if count2[&(r.title.clone(), r.subtitle.clone())] > 1 {
            let mut diff = clean_disambiguator(&r.name, r.slot.as_deref());
            if let Some(ilvl) = r.items.first().and_then(|i| i.ilevel) {
                let tag = format!("ilvl {ilvl}");
                if r.subtitle.contains(&tag) {
                    diff = diff
                        .replace(&tag, "")
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ");
                }
            }
            if !diff.is_empty() {
                r.subtitle = if r.subtitle.is_empty() {
                    diff
                } else {
                    format!("{} · {diff}", r.subtitle)
                };
            }
        }
    }
}

fn sort_rows(rows: &mut [Row]) {
    rows.sort_by(|a, b| {
        let sa = a.score.map(|s| s.pct).unwrap_or(f64::NEG_INFINITY);
        let sb = b.score.map(|s| s.pct).unwrap_or(f64::NEG_INFINITY);
        sb.total_cmp(&sa).then(a.name.cmp(&b.name))
    });
}

/// Re-scores an existing report for another focus without reading files again.
pub fn refocus(report: &mut Report, focus: Focus) {
    let rank_stages = ranking_stages(&report.baselines, focus);
    for r in &mut report.rows {
        r.score = score_with_stages(&r.deltas, rank_stages);
    }
    report.focus = focus;
    sort_rows(&mut report.rows);
}

fn make_row(
    name: &str,
    def: Option<&ProfilesetDef>,
    meta: Option<&MetaEntry>,
    db: &ItemDb,
    equipped: &HashMap<String, String>,
    deltas: BTreeMap<Tag, Delta>,
    rank_stages: RankingStages,
) -> Row {
    let items: Vec<ItemSpec> = def.map(|d| d.items.clone()).unwrap_or_default();
    let talents = def.and_then(|d| d.talents.clone());
    let label = def
        .and_then(|d| d.label.clone())
        .filter(|l| is_row_label(l));
    let item_name = |spec: &ItemSpec| db.get(spec.id).map(|i| i.name.clone());

    let mut info: Option<ItemInfo> = None;
    let mut slot = None;
    let (title, mut subtitle, mut origin);
    if let Some(m) = meta {
        let i = from_source_fields(&m.item, &m.source, &m.boss);
        title = if m.item.is_empty() {
            pretty_name(name)
        } else {
            m.item.clone()
        };
        subtitle = [i.instance.clone(), i.boss.clone()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
        slot = (!m.slot.is_empty())
            .then(|| crate::simc_input::norm_slot(&m.slot))
            .or_else(|| (items.len() == 1).then(|| items[0].slot.clone()));
        origin = origin_from_meta(m);
        info = Some(i);
    } else if talents.is_some() && items.is_empty() {
        title = label.clone().unwrap_or_else(|| pretty_name(name));
        subtitle = "Talent build".into();
        origin = Origin::Talent;
    } else if items.len() == 1 {
        let it = &items[0];
        let i = db.get(it.id).cloned();
        title = i
            .as_ref()
            .map(|i| i.name.clone())
            .unwrap_or_else(|| pretty_name(name));
        subtitle = i
            .as_ref()
            .map(|i| {
                [i.instance.clone(), i.boss.clone()]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" · ")
            })
            .unwrap_or_default();
        slot = Some(it.slot.clone());
        origin = match i.as_ref().map(|i| i.kind) {
            Some(SourceKind::Dungeon | SourceKind::Raid | SourceKind::Delves) => Origin::Drop,
            Some(SourceKind::Tier) => Origin::Tier,
            _ => Origin::Other,
        };
        info = i;
    } else if items.len() > 1 {
        let lname_combo = name.to_lowercase();
        let all_trinkets = items.iter().all(|i| slot_group(&i.slot) == "trinket");
        let all_rings = items.iter().all(|i| slot_group(&i.slot) == "finger");
        title = label.clone().unwrap_or_else(|| {
            if lname_combo.starts_with("owned_pair_") || lname_combo.starts_with("bag_pair_") {
                if all_trinkets {
                    "Owned Trinket Pair".into()
                } else if all_rings {
                    "Owned Ring Pair".into()
                } else {
                    "Owned Gear Pair".into()
                }
            } else {
                pretty_name(name)
            }
        });
        subtitle = items
            .iter()
            .map(|i| item_name(i).unwrap_or_else(|| format!("item {}", i.id)))
            .collect::<Vec<_>>()
            .join(" + ");
        origin = Origin::Combo;
    } else {
        title = label.clone().unwrap_or_else(|| pretty_name(name));
        subtitle = def
            .map(|d| d.other.join(", "))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Unmapped · no gear/talent overrides in JSON".into());
        origin = Origin::Other;
    }
    let lname = name.to_lowercase();
    if lname.starts_with("bag_") || lname.starts_with("owned_") {
        origin = Origin::Owned;
    }
    if origin == Origin::Owned && subtitle.is_empty() {
        subtitle = "In your bags".into();
    }
    if let Some(s) = &slot {
        let sl = slot_label(s);
        subtitle = if subtitle.is_empty() {
            sl
        } else {
            format!("{sl} · {subtitle}")
        };
    }
    let replaces = slot.as_ref().and_then(|s| equipped.get(s).cloned());
    let score = score_with_stages(&deltas, rank_stages);
    let item_id = meta
        .map(|m| m.id)
        .filter(|id| *id != 0)
        .or_else(|| (items.len() == 1).then(|| items[0].id));
    Row {
        name: name.to_string(),
        title,
        subtitle,
        slot,
        items,
        info,
        origin,
        talents,
        deltas,
        score,
        mapped: def.is_some() || meta.is_some(),
        replaces,
        item_id,
    }
}

/// Drop sources ranked by best real gain, then by number of upgrades.
pub fn farm_sources(report: &Report) -> Vec<FarmSource> {
    let mut by: BTreeMap<String, FarmSource> = BTreeMap::new();
    // Best score per (source, item) so a ring simmed in both slots counts once.
    let mut seen: HashMap<(String, String), usize> = HashMap::new();
    for (i, r) in report.rows.iter().enumerate() {
        if !matches!(r.origin, Origin::Drop | Origin::Catalyst) {
            continue;
        }
        let Some(info) = &r.info else { continue };
        let Some(inst) = &info.instance else { continue };
        let key = (inst.clone(), r.title.clone());
        if seen.contains_key(&key) {
            continue; // rows are sorted, so the first one is the best
        }
        seen.insert(key, i);
        let f = by.entry(inst.clone()).or_insert_with(|| FarmSource {
            name: inst.clone(),
            kind: info.kind,
            upgrades: 0,
            noise: 0,
            best: 0.0,
            sum: 0.0,
            rows: Vec::new(),
        });
        f.rows.push(i);
        if r.real_gain() {
            f.upgrades += 1;
            f.best = f.best.max(r.score.map(|s| s.pct).unwrap_or(0.0));
        } else if r.noise() {
            f.noise += 1;
        }
    }
    for f in by.values_mut() {
        let mut best_per_group: HashMap<String, f64> = HashMap::new();
        for &i in &f.rows {
            let r = &report.rows[i];
            if !r.real_gain() {
                continue;
            }
            let g = slot_group(r.slot.as_deref().unwrap_or("")).to_string();
            let v = r.score.map(|s| s.pct).unwrap_or(0.0);
            let e = best_per_group.entry(g).or_insert(0.0);
            *e = e.max(v);
        }
        f.sum = best_per_group.values().sum();
    }
    let mut out: Vec<FarmSource> = by.into_values().collect();
    out.sort_by(|a, b| {
        b.best
            .total_cmp(&a.best)
            .then(b.upgrades.cmp(&a.upgrades))
            .then(a.name.cmp(&b.name))
    });
    out
}

/// The single best action: the top real gain that is not a talent change.
pub fn top_action(report: &Report) -> Option<&Row> {
    report
        .rows
        .iter()
        .find(|r| r.real_gain() && r.origin != Origin::Talent)
}

/// The single best real-gain row of any origin (gear, combo, or talent) in this report.
pub fn best_row(report: &Report) -> Option<&Row> {
    report.rows.iter().find(|r| r.real_gain())
}

/// Best real gain among items already owned.
pub fn swap_now(report: &Report) -> Option<&Row> {
    report
        .rows
        .iter()
        .find(|r| r.real_gain() && r.origin == Origin::Owned)
}

/// Best real talent change, if any.
pub fn best_talents(report: &Report) -> Option<&Row> {
    report
        .rows
        .iter()
        .find(|r| r.real_gain() && r.origin == Origin::Talent)
}

/// KeystoneLoot entry for a single-item drop row. Tier S for the best real gain in its slot
/// group, A for the rest, Catalyst for catalyst bases.
pub fn ksl_item(row: &Row, best_in_group: bool) -> Option<KslItem> {
    let it = row.items.first().filter(|_| row.items.len() == 1)?;
    let id = row.item_id?;
    let (tier, bonus) = if row.origin == Origin::Catalyst {
        (ksl::TIER_CATALYST, ksl::CATALYST_BONUS.to_vec())
    } else if best_in_group {
        (ksl::TIER_S, vec![ksl::MYTH_BONUS])
    } else {
        (ksl::TIER_A, vec![ksl::MYTH_BONUS])
    };
    Some(KslItem {
        item_id: id,
        tier,
        bonus_ids: bonus,
        gems: it.gems.clone(),
        enchant: it.enchant,
    })
}

/// Default target list: the best real-gain drop per slot (two for rings and trinkets),
/// one entry per item.
pub fn default_targets(report: &Report) -> Vec<usize> {
    let mut seen = std::collections::HashSet::new();
    let mut per_group: HashMap<String, usize> = HashMap::new();
    let mut out = Vec::new();
    for (i, r) in report.rows.iter().enumerate() {
        let Some(id) = r.item_id else { continue };
        if !matches!(r.origin, Origin::Drop | Origin::Catalyst)
            || !r.real_gain()
            || r.items.len() != 1
            || !seen.insert(id)
        {
            continue;
        }
        let g = slot_group(r.slot.as_deref().unwrap_or("")).to_string();
        let cap = if matches!(g.as_str(), "finger" | "trinket") {
            2
        } else {
            1
        };
        let n = per_group.entry(g).or_insert(0);
        if *n < cap {
            *n += 1;
            out.push(i);
        }
    }
    out
}

/// KeystoneLoot string for the chosen rows.
pub fn ksl_string(report: &Report, chosen: &[usize]) -> Result<String, String> {
    let spec_id = ksl::spec_id(&report.spec).ok_or(format!("unknown spec '{}'", report.spec))?;
    let mut best_group: HashMap<String, f64> = HashMap::new();
    for &i in chosen {
        let Some(r) = report.rows.get(i) else {
            continue;
        };
        let g = slot_group(r.slot.as_deref().unwrap_or("")).to_string();
        let v = r.score.map(|s| s.pct).unwrap_or(0.0);
        let e = best_group.entry(g).or_insert(f64::NEG_INFINITY);
        *e = e.max(v);
    }
    let items: Vec<KslItem> = chosen
        .iter()
        .filter_map(|&i| {
            let r = report.rows.get(i)?;
            let g = slot_group(r.slot.as_deref().unwrap_or(""));
            let best = best_group
                .get(g)
                .is_some_and(|b| r.score.map(|s| s.pct).unwrap_or(0.0) >= *b);
            ksl_item(r, best)
        })
        .collect();
    if items.is_empty() {
        return Err("no targets chosen".into());
    }
    ksl::encode(&ksl::single(spec_id, items))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(pct: f64, err: f64) -> Delta {
        Delta { pct, err, dps: 0.0 }
    }

    #[test]
    fn noise_rule() {
        assert!(d(0.2, 0.12).noise());
        assert!(!d(0.3, 0.12).noise());
        assert!(d(-0.1, 0.12).noise());
        assert!(d(1.0, 0.1).real_gain());
        assert!(!d(-1.0, 0.1).real_gain());
    }

    #[test]
    fn focus_scores() {
        let mut m = BTreeMap::new();
        m.insert(Tag::T1, d(1.0, 0.1));
        m.insert(Tag::T5, d(2.0, 0.1));
        m.insert(Tag::Route, d(3.0, 0.1));
        assert_eq!(score(&m, Focus::MPlus).unwrap().pct, 3.0);
        assert_eq!(score(&m, Focus::Raid).unwrap().pct, 1.0);
        assert_eq!(score(&m, Focus::Both).unwrap().pct, 2.0);
        m.remove(&Tag::Route);
        assert_eq!(score(&m, Focus::MPlus).unwrap().pct, 2.0);
    }

    #[test]
    fn pretty_names() {
        assert_eq!(pretty_name("C_trinket1_Lightspire_Core"), "Lightspire Core");
        assert_eq!(pretty_name("bag_head_Miststalker334"), "Miststalker334");
        assert_eq!(pretty_name("T2d_Omn_CritOverload"), "T2d Omn CritOverload");
        assert_eq!(pretty_name("tal_Saved_Delve"), "Saved Delve");
    }

    #[test]
    fn disambiguate_uses_ilvl_and_human_labels_instead_of_raw_profileset_ids() {
        use crate::simc_json::parse_stage;
        use std::time::SystemTime;

        let json = r#"{
            "version": "1210-01",
            "sim": {
                "options": { "fight_style": "Patchwerk", "desired_targets": 1 },
                "players": [{
                    "name": "Nemreaper",
                    "specialization": "Subtlety Rogue",
                    "collected_data": { "dps": { "mean": 100000.0, "mean_std_dev": 50.0 } }
                }],
                "profilesets": {
                    "results": [
                        {
                            "name": "C_trinket1_Flask_341",
                            "mean": 103000.0,
                            "mean_std_dev": 50.0,
                            "overrides": { "gear": { "trinket1": { "item_id": 220001, "item_level": 341 } } }
                        },
                        {
                            "name": "C_trinket1_Flask_334",
                            "mean": 102000.0,
                            "mean_std_dev": 50.0,
                            "overrides": { "gear": { "trinket1": { "item_id": 220001, "item_level": 334 } } }
                        },
                        {
                            "name": "OWNED_PAIR_Flask340_Tendril340",
                            "mean": 104000.0,
                            "mean_std_dev": 50.0,
                            "overrides": {
                                "gear": {
                                    "trinket1": { "item_id": 220001, "item_level": 340 },
                                    "trinket2": { "item_id": 220002, "item_level": 340 }
                                }
                            }
                        }
                    ]
                }
            }
        }"#;
        let mut stages = BTreeMap::new();
        stages.insert(Tag::T1, parse_stage(json).unwrap());
        let run = Run {
            id: "test_disambig".into(),
            dir: PathBuf::new(),
            stages: BTreeMap::new(),
            meta: None,
            modified: SystemTime::UNIX_EPOCH,
        };
        let mut db = ItemDb::default();
        db.insert(
            220001,
            ItemInfo {
                name: "Freightrunner's Flask".into(),
                kind: SourceKind::Dungeon,
                instance: Some("Murder Row".into()),
                boss: Some("Zaen Bladesorrow".into()),
            },
        );
        db.insert(
            220002,
            ItemInfo {
                name: "Twisted Horror's Tendril".into(),
                kind: SourceKind::Raid,
                instance: Some("Raid".into()),
                boss: Some("Boss".into()),
            },
        );
        let inputs = Inputs::default();
        let rep = build_from_stages(
            &run,
            &stages,
            &[],
            &Context {
                db: &db,
                inputs: &inputs,
            },
            Focus::Raid,
        );
        let pair = rep
            .rows
            .iter()
            .find(|r| r.name == "OWNED_PAIR_Flask340_Tendril340")
            .unwrap();
        assert_eq!(pair.title, "Owned Trinket Pair");

        let f341 = rep
            .rows
            .iter()
            .find(|r| r.name == "C_trinket1_Flask_341")
            .unwrap();
        assert!(
            f341.subtitle.contains("ilvl 341") && !f341.subtitle.contains("C_trinket1"),
            "unexpected subtitle: {}",
            f341.subtitle
        );

        let cleaned = clean_disambiguator("KITHIX_Hands_Aberrant_334_tier_14049", Some("hands"));
        assert!(!cleaned.contains("14049") && !cleaned.contains('_') && cleaned.contains("Kithix"));
    }

    #[test]
    fn standalone_json2_classifies_gear_and_talents_and_carries_scale_factors() {
        use crate::simc_json::parse_stage;
        use std::time::SystemTime;

        // 1. Standalone JSON2 gear + unmapped + scale_factors + both mean_std_dev & mean_stddev
        let gear_json = r#"{
            "version": "1210-01",
            "sim": {
                "options": { "fight_style": "Patchwerk", "desired_targets": 1 },
                "players": [{
                    "name": "Nemranger",
                    "specialization": "Marksmanship Hunter",
                    "collected_data": { "dps": { "mean": 100000.0, "mean_std_dev": 100.0 } },
                    "gear": { "finger1": { "name": "old_ring", "encoded_item": "old,id=100", "ilevel": 321 } },
                    "scale_factors": { "Crit": 14.2, "Haste": 11.1, "Mastery": 13.4, "Vers": 8.5 }
                }],
                "profilesets": {
                    "results": [
                        {
                            "name": "ring_swap_raidbots",
                            "mean": 104000.0,
                            "mean_std_dev": 80.0,
                            "overrides": {
                                "gear": {
                                    "finger1": { "item_id": 158366, "item_level": 334 }
                                }
                            }
                        },
                        {
                            "name": "unmapped_plain_set",
                            "mean": 102000.0,
                            "mean_stddev": 90.0
                        }
                    ]
                }
            }
        }"#;
        let stage = parse_stage(gear_json).unwrap();
        let mut stages = BTreeMap::new();
        stages.insert(Tag::T1, stage);
        let run = Run {
            id: "standalone_gear".into(),
            dir: PathBuf::new(),
            stages: BTreeMap::new(),
            meta: None,
            modified: SystemTime::UNIX_EPOCH,
        };
        let mut db = ItemDb::default();
        db.insert(
            158366,
            ItemInfo {
                name: "Charged Sandstone Band".into(),
                kind: SourceKind::Dungeon,
                instance: Some("Temple".into()),
                boss: Some("Galvazzt".into()),
            },
        );
        let inputs = Inputs::default();
        let rep = build_from_stages(
            &run,
            &stages,
            &[],
            &Context {
                db: &db,
                inputs: &inputs,
            },
            Focus::Raid,
        );
        assert_eq!(rep.kind, RunKind::Gear);
        // Scale factors flow through to Report
        let (sw_label, sw) = rep.focus_scale_factors().unwrap();
        assert_eq!(sw_label, "1 Target");
        assert_eq!(sw[0].0, "Crit");
        assert!((sw[0].1 - 14.2).abs() < 1e-6);
        assert_eq!(sw[1].0, "Mastery");

        // Gear override row resolved with ItemDb + slot + farm source
        let gear_row = rep
            .rows
            .iter()
            .find(|r| r.name == "ring_swap_raidbots")
            .unwrap();
        assert!(gear_row.mapped);
        assert_eq!(gear_row.title, "Charged Sandstone Band");
        assert_eq!(gear_row.slot.as_deref(), Some("finger1"));
        assert_eq!(gear_row.item_id, Some(158366));
        assert_eq!(gear_row.origin, Origin::Drop);
        assert!(gear_row.score.unwrap().err > 0.0);
        let farms = farm_sources(&rep);
        assert_eq!(farms.len(), 1);
        assert_eq!(farms[0].name, "Temple");

        // Unmapped row preserves upstream mean_stddev uncertainty and flags unavailable detail
        let unmapped = rep
            .rows
            .iter()
            .find(|r| r.name == "unmapped_plain_set")
            .unwrap();
        assert!(!unmapped.mapped);
        assert!(unmapped.subtitle.contains("Unmapped"));
        assert!(unmapped.score.unwrap().err > 0.0);

        // 2. Standalone JSON2 talent comparison (no .simc file)
        let tal_json = r#"{
            "version": "1210-01",
            "sim": {
                "options": { "fight_style": "DungeonSlice", "desired_targets": 1 },
                "players": [{
                    "name": "Nemreaper",
                    "specialization": "Subtlety Rogue",
                    "collected_data": { "dps": { "mean": 100000.0, "mean_std_dev": 100.0 } }
                }],
                "profilesets": {
                    "results": [
                        {
                            "name": "build_aoe_cleave",
                            "mean": 105000.0,
                            "mean_stddev": 75.0,
                            "overrides": {
                                "talents": "CUQA5HmDzx68KWyrW_AOE"
                            }
                        },
                        {
                            "name": "build_single_target",
                            "mean": 99000.0,
                            "mean_std_dev": 75.0,
                            "overrides": {
                                "talents": "CUQA5HmDzx68KWyrW_ST"
                            }
                        }
                    ]
                }
            }
        }"#;
        let t_stage = parse_stage(tal_json).unwrap();
        let mut t_stages = BTreeMap::new();
        t_stages.insert(Tag::Slice, t_stage);
        let t_run = Run {
            id: "standalone_talents".into(),
            dir: PathBuf::new(),
            stages: BTreeMap::new(),
            meta: None,
            modified: SystemTime::UNIX_EPOCH,
        };
        let t_rep = build_from_stages(
            &t_run,
            &t_stages,
            &[],
            &Context {
                db: &db,
                inputs: &inputs,
            },
            Focus::MPlus,
        );
        assert_eq!(t_rep.kind, RunKind::Talents);
        assert_eq!(t_rep.rows.len(), 2);
        assert!(
            t_rep
                .rows
                .iter()
                .all(|r| r.origin == Origin::Talent && r.mapped)
        );
        assert_eq!(
            t_rep.rows[0].talents.as_deref(),
            Some("CUQA5HmDzx68KWyrW_AOE")
        );
        assert!(t_rep.rows[0].score.unwrap().err > 0.0);
    }

    #[test]
    fn s1_matches_simc_definitions_by_run_id_before_best_match_fallback() {
        use crate::simc_json::parse_stage;
        use std::time::SystemTime;

        let dir = std::env::temp_dir().join(format!(
            "nem_sim_coach_s1_run_id_match_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Two runs in the same sims/ folder share the exact same profileset name
        // (`combo_1_head_chest`) but define different items.
        std::fs::write(
            dir.join("run_a.simc"),
            "profileset.\"combo_1_head_chest\"+=head=,id=111111,ilevel=334\n\
             profileset.\"combo_1_head_chest\"+=chest=,id=222222,ilevel=334\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("run_b.simc"),
            "profileset.\"combo_1_head_chest\"+=head=,id=333333,ilevel=341\n\
             profileset.\"combo_1_head_chest\"+=chest=,id=444444,ilevel=341\n",
        )
        .unwrap();

        let stage_json = r#"{
            "version": "1210-01",
            "sim": {
                "options": { "fight_style": "Patchwerk", "desired_targets": 1 },
                "players": [{
                    "name": "Nemreaper",
                    "specialization": "Subtlety Rogue",
                    "collected_data": { "dps": { "mean": 100000.0, "mean_std_dev": 50.0 } }
                }],
                "profilesets": {
                    "results": [
                        { "name": "combo_1_head_chest", "mean": 104000.0, "mean_std_dev": 60.0 }
                    ]
                }
            }
        }"#;
        let inputs = Inputs::load(&dir);
        let db = ItemDb::default();
        let make_report = |run_id: &str| {
            let mut stages = BTreeMap::new();
            stages.insert(Tag::T1, parse_stage(stage_json).unwrap());
            let run = Run {
                id: run_id.into(),
                dir: dir.clone(),
                stages: BTreeMap::new(),
                meta: None,
                modified: SystemTime::UNIX_EPOCH,
            };
            build_from_stages(
                &run,
                &stages,
                &[],
                &Context {
                    db: &db,
                    inputs: &inputs,
                },
                Focus::Raid,
            )
        };

        let rep_a = make_report("run_a");
        let rep_b = make_report("run_b");
        let ids_a: Vec<u32> = rep_a.rows[0].items.iter().map(|i| i.id).collect();
        let ids_b: Vec<u32> = rep_b.rows[0].items.iter().map(|i| i.id).collect();
        assert_eq!(ids_a, vec![111111, 222222]);
        assert_eq!(ids_b, vec![333333, 444444]);
        assert_eq!(rep_a.rows[0].origin, Origin::Combo);
        assert_eq!(rep_b.rows[0].origin, Origin::Combo);

        // When two .simc files tie for coverage, an unmatched run refuses to guess.
        let rep_ambiguous = make_report("legacy_unmatched");
        assert!(rep_ambiguous.rows[0].items.is_empty());

        // When only a single .simc file covers all profilesets with no tie, legacy fallback works.
        std::fs::remove_file(dir.join("run_b.simc")).unwrap();
        let inputs_unique = Inputs::load(&dir);
        let mut stages_u = BTreeMap::new();
        stages_u.insert(Tag::T1, parse_stage(stage_json).unwrap());
        let run_u = Run {
            id: "legacy_unmatched".into(),
            dir: dir.clone(),
            stages: BTreeMap::new(),
            meta: None,
            modified: SystemTime::UNIX_EPOCH,
        };
        let rep_legacy = build_from_stages(
            &run_u,
            &stages_u,
            &[],
            &Context {
                db: &db,
                inputs: &inputs_unique,
            },
            Focus::Raid,
        );
        assert_eq!(rep_legacy.rows[0].items.len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn s18_zero_or_non_positive_baseline_reports_stage_error_without_nan_or_inf() {
        use crate::simc_json::parse_stage;
        use std::time::SystemTime;

        let zero_json = r#"{
            "version": "1210-01",
            "sim": {
                "options": { "fight_style": "Patchwerk", "desired_targets": 1 },
                "players": [{
                    "name": "Zero",
                    "specialization": "Subtlety Rogue",
                    "collected_data": { "dps": { "mean": 0.0, "mean_std_dev": 0.0 } }
                }],
                "profilesets": {
                    "results": [
                        { "name": "bag_head_Test", "mean": 1000.0, "mean_std_dev": 10.0 }
                    ]
                }
            }
        }"#;
        let mut stages = BTreeMap::new();
        stages.insert(Tag::T1, parse_stage(zero_json).unwrap());
        let run = Run {
            id: "zero_base".into(),
            dir: PathBuf::new(),
            stages: BTreeMap::new(),
            meta: None,
            modified: SystemTime::UNIX_EPOCH,
        };
        let db = ItemDb::default();
        let inputs = Inputs::default();
        let rep = build_from_stages(
            &run,
            &stages,
            &[],
            &Context {
                db: &db,
                inputs: &inputs,
            },
            Focus::Raid,
        );
        assert!(
            rep.stage_errors
                .iter()
                .any(|e| e.contains("invalid baseline DPS")),
            "expected invalid baseline stage error, got: {:?}",
            rep.stage_errors
        );
        assert_eq!(rep.rows.len(), 1);
        assert!(rep.rows[0].deltas.is_empty());
        assert!(rep.rows[0].score.is_none());
    }

    #[test]
    fn b1_rank_guards_non_finite_deltas_and_oob_ksl_indices() {
        use crate::simc_json::parse_stage;
        use std::time::SystemTime;

        // Non-finite Delta values must always be treated as noise and never real_gain.
        let nan_d = Delta {
            pct: f64::NAN,
            err: 0.1,
            dps: 0.0,
        };
        assert!(nan_d.noise());
        assert!(!nan_d.real_gain());
        let inf_d = Delta {
            pct: f64::INFINITY,
            err: 0.1,
            dps: f64::INFINITY,
        };
        assert!(inf_d.noise());
        assert!(!inf_d.real_gain());

        // Subnormal baseline + huge profileset mean must not produce Infinity/NaN deltas.
        let overflow_json = r#"{
            "version": "1210-01",
            "sim": {
                "options": { "fight_style": "Patchwerk", "desired_targets": 1 },
                "players": [{
                    "name": "Subnormal",
                    "specialization": "Subtlety Rogue",
                    "collected_data": { "dps": { "mean": 1e-308, "mean_std_dev": 0.0 } }
                }],
                "profilesets": {
                    "results": [
                        { "name": "bag_head_Huge", "mean": 1e308, "mean_std_dev": 1.0 }
                    ]
                }
            }
        }"#;
        let mut stages = BTreeMap::new();
        stages.insert(Tag::T1, parse_stage(overflow_json).unwrap());
        let run = Run {
            id: "overflow_base".into(),
            dir: PathBuf::new(),
            stages: BTreeMap::new(),
            meta: None,
            modified: SystemTime::UNIX_EPOCH,
        };
        let db = ItemDb::default();
        let inputs = Inputs::default();
        let rep = build_from_stages(
            &run,
            &stages,
            &[],
            &Context {
                db: &db,
                inputs: &inputs,
            },
            Focus::Raid,
        );
        assert!(
            !rep.rows[0].real_gain(),
            "non-finite delta must not be a real gain"
        );
        assert!(
            rep.rows[0]
                .deltas
                .values()
                .all(|d| d.pct.is_finite() && d.err.is_finite()),
            "deltas must never contain non-finite floats: {:?}",
            rep.rows[0].deltas
        );

        // Out-of-bounds chosen row indices in ksl_string must return Err instead of panicking.
        assert!(ksl_string(&rep, &[999]).is_err());
    }

    #[test]
    fn p1_2_missing_ranking_stage_gets_none_and_sorts_last_in_build_and_refocus() {
        use crate::simc_json::parse_stage;
        use std::time::SystemTime;

        // T1 has rows A (+1%), B (+10%), C (-2%); T5 has only A (+1%) and C (-2%) (B missing!).
        let t1_json = r#"{
            "version": "1210-01",
            "sim": {
                "options": { "fight_style": "Patchwerk", "desired_targets": 1 },
                "players": [{
                    "name": "Nemreaper",
                    "specialization": "Subtlety Rogue",
                    "collected_data": { "dps": { "mean": 100000.0, "mean_std_dev": 50.0 } }
                }],
                "profilesets": {
                    "results": [
                        { "name": "row_a", "mean": 101000.0, "mean_std_dev": 50.0 },
                        { "name": "row_b_only_t1", "mean": 110000.0, "mean_std_dev": 50.0 },
                        { "name": "row_c_loss", "mean": 98000.0, "mean_std_dev": 50.0 }
                    ]
                }
            }
        }"#;
        let t5_json = r#"{
            "version": "1210-01",
            "sim": {
                "options": { "fight_style": "Patchwerk", "desired_targets": 5 },
                "players": [{
                    "name": "Nemreaper",
                    "specialization": "Subtlety Rogue",
                    "collected_data": { "dps": { "mean": 100000.0, "mean_std_dev": 50.0 } }
                }],
                "profilesets": {
                    "results": [
                        { "name": "row_a", "mean": 101000.0, "mean_std_dev": 50.0 },
                        { "name": "row_c_loss", "mean": 98000.0, "mean_std_dev": 50.0 }
                    ]
                }
            }
        }"#;
        let mut stages = BTreeMap::new();
        stages.insert(Tag::T1, parse_stage(t1_json).unwrap());
        stages.insert(Tag::T5, parse_stage(t5_json).unwrap());
        let run = Run {
            id: "partial_stage".into(),
            dir: PathBuf::new(),
            stages: BTreeMap::new(),
            meta: None,
            modified: SystemTime::UNIX_EPOCH,
        };
        let db = ItemDb::default();
        let inputs = Inputs::default();
        let mut rep = build_from_stages(
            &run,
            &stages,
            &[],
            &Context {
                db: &db,
                inputs: &inputs,
            },
            Focus::MPlus,
        );

        // Under M+ (ranks by T5), row_b_only_t1 MUST NOT fall back to T1's +10%; it gets None and sorts LAST.
        assert_eq!(
            rep.rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            vec!["row_a", "row_c_loss", "row_b_only_t1"]
        );
        assert!(rep.rows[2].score.is_none());

        // Under Both (report has both T5 and T1), row_b_only_t1 misses T5 so it still gets None and sorts LAST.
        refocus(&mut rep, Focus::Both);
        assert_eq!(
            rep.rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            vec!["row_a", "row_c_loss", "row_b_only_t1"]
        );
        assert!(rep.rows[2].score.is_none());

        // Under Raid (ranks by T1), row_b_only_t1 has T1 so it scores +10% and sorts FIRST.
        refocus(&mut rep, Focus::Raid);
        assert_eq!(rep.rows[0].name, "row_b_only_t1");
        assert!((rep.rows[0].score.unwrap().pct - 10.0).abs() < 1e-6);

        // Switching back to M+ matches build_from_stages identically.
        refocus(&mut rep, Focus::MPlus);
        assert_eq!(rep.rows[2].name, "row_b_only_t1");
        assert!(rep.rows[2].score.is_none());
    }

    #[test]
    fn p1_9_both_focus_does_not_understate_error_when_only_2t_or_3t_exists() {
        use crate::simc_json::parse_stage;
        use std::time::SystemTime;

        for targets in [2u32, 3u32] {
            let tag = if targets == 2 { Tag::T2 } else { Tag::T3 };
            // Standalone score() check.
            let mut deltas = BTreeMap::new();
            deltas.insert(tag, d(2.0, 0.25));
            let sc = score(&deltas, Focus::Both).unwrap();
            assert!((sc.pct - 2.0).abs() < 1e-12);
            assert!(
                (sc.err - 0.25).abs() < 1e-12,
                "Both focus on single {tag:?} stage must keep err=0.25 unchanged, got {}",
                sc.err
            );

            // End-to-end build_from_stages + refocus + focus_scale_factors check.
            let json = format!(
                r#"{{
                    "version": "1210-01",
                    "sim": {{
                        "options": {{ "fight_style": "Patchwerk", "desired_targets": {targets} }},
                        "players": [{{
                            "name": "Nem",
                            "specialization": "Subtlety Rogue",
                            "collected_data": {{ "dps": {{ "mean": 100000.0, "mean_std_dev": 100.0 }} }},
                            "scale_factors": {{ "Crit": 12.0, "Haste": 10.0 }}
                        }}],
                        "profilesets": {{
                            "results": [
                                {{ "name": "item_x", "mean": 102000.0, "mean_std_dev": 100.0 }}
                            ]
                        }}
                    }}
                }}"#
            );
            let mut stages = BTreeMap::new();
            stages.insert(tag, parse_stage(&json).unwrap());
            let run = Run {
                id: format!("only_{targets}t"),
                dir: PathBuf::new(),
                stages: BTreeMap::new(),
                meta: None,
                modified: SystemTime::UNIX_EPOCH,
            };
            let db = ItemDb::default();
            let inputs = Inputs::default();
            let mut rep = build_from_stages(
                &run,
                &stages,
                &[],
                &Context {
                    db: &db,
                    inputs: &inputs,
                },
                Focus::Both,
            );
            let single_err = rep.rows[0].deltas[&tag].err;
            let both_err = rep.rows[0].score.unwrap().err;
            assert!(
                (both_err - single_err).abs() < 1e-12,
                "build_from_stages Both err ({both_err}) must equal single-stage err ({single_err})"
            );
            refocus(&mut rep, Focus::Both);
            assert!((rep.rows[0].score.unwrap().err - single_err).abs() < 1e-12);
            let (lbl, _) = rep.focus_scale_factors().unwrap();
            assert_eq!(lbl, tag.long());
        }
    }

    #[test]
    fn p1_4_import_without_simc_prefers_overrides_and_never_borrows_partial_or_tied_simc() {
        use crate::simc_json::parse_stage;
        use std::time::SystemTime;

        let dir = std::env::temp_dir().join(format!(
            "nem_sim_coach_p1_4_no_borrow_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Another run's .simc defines `set_a` (wrong item 111111) and does NOT define `set_b`.
        std::fs::write(
            dir.join("other_run.simc"),
            "profileset.\"set_a\"+=head=,id=111111,ilevel=334\n",
        )
        .unwrap();

        let stage_json = r#"{
            "version": "1210-01",
            "sim": {
                "options": { "fight_style": "Patchwerk", "desired_targets": 1 },
                "players": [{
                    "name": "Nem",
                    "specialization": "Subtlety Rogue",
                    "collected_data": { "dps": { "mean": 100000.0, "mean_std_dev": 50.0 } }
                }],
                "profilesets": {
                    "results": [
                        {
                            "name": "set_a",
                            "mean": 103000.0,
                            "mean_std_dev": 50.0,
                            "overrides": { "gear": { "head": { "item_id": 999999, "item_level": 341 } } }
                        },
                        {
                            "name": "set_b",
                            "mean": 102000.0,
                            "mean_std_dev": 50.0
                        }
                    ]
                }
            }
        }"#;
        let inputs = Inputs::load(&dir);
        let db = ItemDb::default();
        let mut stages = BTreeMap::new();
        stages.insert(Tag::T1, parse_stage(stage_json).unwrap());
        let run = Run {
            id: "imported_without_simc".into(),
            dir: dir.clone(),
            stages: BTreeMap::new(),
            meta: None,
            modified: SystemTime::UNIX_EPOCH,
        };
        let rep = build_from_stages(
            &run,
            &stages,
            &[],
            &Context {
                db: &db,
                inputs: &inputs,
            },
            Focus::Raid,
        );
        // `set_a` uses its own JSON overrides (999999), never `other_run.simc`'s 111111.
        let row_a = rep.rows.iter().find(|r| r.name == "set_a").unwrap();
        assert_eq!(row_a.items.len(), 1);
        assert_eq!(row_a.items[0].id, 999999);
        // Partial coverage (`other_run.simc` only has 1 of 2 profilesets) must NOT match `best_for`.
        assert!(inputs.best_for(&["set_a", "set_b"]).is_none());
        let row_b = rep.rows.iter().find(|r| r.name == "set_b").unwrap();
        assert!(!row_b.mapped);

        // Even if `set_a` had NO overrides, partial coverage still refuses to borrow `other_run.simc`.
        let stage_no_ovr = stage_json.replace(
            r#""overrides": { "gear": { "head": { "item_id": 999999, "item_level": 341 } } }"#,
            r#""iterations": 1000"#,
        );
        let mut stages2 = BTreeMap::new();
        stages2.insert(Tag::T1, parse_stage(&stage_no_ovr).unwrap());
        let rep2 = build_from_stages(
            &run,
            &stages2,
            &[],
            &Context {
                db: &db,
                inputs: &inputs,
            },
            Focus::Raid,
        );
        let row_a2 = rep2.rows.iter().find(|r| r.name == "set_a").unwrap();
        assert!(row_a2.items.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
