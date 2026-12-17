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
        self.pct.abs() < NOISE_SIGMAS * self.err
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
                (Some(m_tag), Some(r_tag)) => {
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
                    (format!("{} + {}", m_tag.short(), r_tag.short()), sort_map(&avg))
                }
                (Some(t), None) | (None, Some(t)) => {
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
        Focus::MPlus => &[Tag::Route, Tag::Slice, Tag::T5, Tag::T8],
        Focus::Raid => &[Tag::T1],
        Focus::Both => &[],
    }
}

pub fn score(deltas: &BTreeMap<Tag, Delta>, focus: Focus) -> Option<Delta> {
    let pick = |f: Focus| focus_tags(f).iter().find_map(|t| deltas.get(t).copied());
    match focus {
        Focus::Both => match (pick(Focus::MPlus), pick(Focus::Raid)) {
            (Some(a), Some(b)) => Some(Delta {
                pct: (a.pct + b.pct) / 2.0,
                err: (a.err * a.err + b.err * b.err).sqrt() / 2.0,
                dps: (a.dps + b.dps) / 2.0,
            }),
            (a, b) => a.or(b),
        },
        f => pick(f).or_else(|| deltas.values().next().copied()),
    }
}

/// Profileset definitions found in `.simc` files of one folder.
#[derive(Default)]
pub struct Inputs {
    files: Vec<(PathBuf, HashMap<String, ProfilesetDef>)>,
}

impl Inputs {
    pub fn load(dir: &Path) -> Inputs {
        let mut files = Vec::new();
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()) != Some("simc") {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(&p) else {
                    continue;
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
        files.sort_by(|a, b| a.0.cmp(&b.0));
        Inputs { files }
    }

    /// The definitions of the file that covers the most of `names`.
    pub fn best_for(&self, names: &[&str]) -> Option<&HashMap<String, ProfilesetDef>> {
        self.files
            .iter()
            .map(|(_, d)| (names.iter().filter(|n| d.contains_key(**n)).count(), d))
            .filter(|(n, _)| *n > 0)
            .max_by_key(|(n, _)| *n)
            .map(|(_, d)| d)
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

fn slot_label(slot: &str) -> String {
    match slot {
        "finger1" => "Ring 1".into(),
        "finger2" => "Ring 2".into(),
        "trinket1" => "Trinket 1".into(),
        "trinket2" => "Trinket 2".into(),
        "main_hand" => "Main hand".into(),
        "off_hand" => "Off hand".into(),
        s => title_case_token(s),
    }
}

/// Paired slots count as one group for farm sums.
fn slot_group(slot: &str) -> &str {
    slot.trim_end_matches(['1', '2'])
}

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
    build_from_stages(run, stages, stage_errors, ctx, focus)
}

pub fn build_from_stages(
    run: &Run,
    stages: BTreeMap<Tag, Stage>,
    stage_errors: Vec<String>,
    ctx: &Context,
    focus: Focus,
) -> Report {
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
    let scale_factors: BTreeMap<Tag, BTreeMap<String, f64>> = stages
        .iter()
        .filter(|(_, s)| !s.scale_factors.is_empty())
        .map(|(t, s)| (*t, s.scale_factors.clone()))
        .collect();

    // Profileset names in first-seen order across stages.
    let mut names: Vec<String> = Vec::new();
    let mut results: HashMap<(Tag, String), (f64, f64)> = HashMap::new();
    let mut override_defs: HashMap<String, ProfilesetDef> = HashMap::new();
    for (tag, s) in &stages {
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
    let defs = ctx.inputs.best_for(&name_refs);

    let mut rows: Vec<Row> = names
        .iter()
        .map(|n| {
            let def = defs
                .and_then(|d| d.get(n))
                .or_else(|| override_defs.get(n));
            let m = meta.get(n);
            let mut deltas = BTreeMap::new();
            for (tag, b) in &baselines {
                if let Some((mean, err)) = results.get(&(*tag, n.clone())) {
                    deltas.insert(
                        *tag,
                        Delta {
                            pct: (mean - b.mean) / b.mean * 100.0,
                            err: (err * err + b.err * b.err).sqrt() / b.mean * 100.0,
                            dps: mean - b.mean,
                        },
                    );
                }
            }
            make_row(n, def, m, ctx.db, &equipped_by_slot, deltas, focus)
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

/// Rows that share a title and subtitle get their profileset name added to the subtitle.
fn disambiguate(rows: &mut [Row]) {
    let mut count: HashMap<(String, String), usize> = HashMap::new();
    for r in rows.iter() {
        *count
            .entry((r.title.clone(), r.subtitle.clone()))
            .or_default() += 1;
    }
    for r in rows.iter_mut() {
        if count[&(r.title.clone(), r.subtitle.clone())] > 1 {
            r.subtitle = if r.subtitle.is_empty() {
                r.name.clone()
            } else {
                format!("{} · {}", r.subtitle, r.name)
            };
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
    for r in &mut report.rows {
        r.score = score(&r.deltas, focus);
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
    focus: Focus,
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
        slot = (!m.slot.is_empty()).then(|| crate::simc_input::norm_slot(&m.slot));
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
        title = label.clone().unwrap_or_else(|| pretty_name(name));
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
    let score = score(&deltas, focus);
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
        let r = &report.rows[i];
        let g = slot_group(r.slot.as_deref().unwrap_or("")).to_string();
        let v = r.score.map(|s| s.pct).unwrap_or(0.0);
        let e = best_group.entry(g).or_insert(f64::NEG_INFINITY);
        *e = e.max(v);
    }
    let items: Vec<KslItem> = chosen
        .iter()
        .filter_map(|&i| {
            let r = &report.rows[i];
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
            stages,
            Vec::new(),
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
        let gear_row = rep.rows.iter().find(|r| r.name == "ring_swap_raidbots").unwrap();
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
        let unmapped = rep.rows.iter().find(|r| r.name == "unmapped_plain_set").unwrap();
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
            t_stages,
            Vec::new(),
            &Context {
                db: &db,
                inputs: &inputs,
            },
            Focus::MPlus,
        );
        assert_eq!(t_rep.kind, RunKind::Talents);
        assert_eq!(t_rep.rows.len(), 2);
        assert!(t_rep.rows.iter().all(|r| r.origin == Origin::Talent && r.mapped));
        assert_eq!(
            t_rep.rows[0].talents.as_deref(),
            Some("CUQA5HmDzx68KWyrW_AOE")
        );
        assert!(t_rep.rows[0].score.unwrap().err > 0.0);
    }
}
