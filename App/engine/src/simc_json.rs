//! Reads one SimC JSON2 stage file: the baseline actor and its profileset results.
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

/// A fight-style stage. File names end in `_<tag>.json` (legacy) or are `<tag>.json` (runs).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Tag {
    T1,
    T2,
    T3,
    T5,
    T8,
    Route,
    Slice,
}

impl Tag {
    pub const ALL: [Tag; 7] = [
        Tag::T1,
        Tag::T2,
        Tag::T3,
        Tag::T5,
        Tag::T8,
        Tag::Route,
        Tag::Slice,
    ];

    pub fn parse(s: &str) -> Option<Tag> {
        match s {
            "1t" => Some(Tag::T1),
            "2t" => Some(Tag::T2),
            "3t" => Some(Tag::T3),
            "5t" => Some(Tag::T5),
            "8t" => Some(Tag::T8),
            "rt" => Some(Tag::Route),
            "ds" => Some(Tag::Slice),
            _ => None,
        }
    }
    pub fn code(self) -> &'static str {
        match self {
            Tag::T1 => "1t",
            Tag::T2 => "2t",
            Tag::T3 => "3t",
            Tag::T5 => "5t",
            Tag::T8 => "8t",
            Tag::Route => "rt",
            Tag::Slice => "ds",
        }
    }
    /// Short column label.
    pub fn short(self) -> &'static str {
        match self {
            Tag::T1 => "1T",
            Tag::T2 => "2T",
            Tag::T3 => "3T",
            Tag::T5 => "5T",
            Tag::T8 => "8T",
            Tag::Route => "M+",
            Tag::Slice => "M+",
        }
    }
    pub fn long(self) -> &'static str {
        match self {
            Tag::T1 => "1 Target",
            Tag::T2 => "2 Target",
            Tag::T3 => "3 Target",
            Tag::T5 => "5 Target",
            Tag::T8 => "8 Target",
            Tag::Route => "M+ Route",
            Tag::Slice => "Dungeon Slice",
        }
    }
    /// True for the stages that stand for M+.
    pub fn is_mplus(self) -> bool {
        matches!(self, Tag::Route | Tag::Slice)
    }
}

#[derive(Clone, Debug)]
pub struct GearItem {
    pub slot: String,
    pub name: String,
    pub encoded: String,
    pub ilevel: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OverrideGearItem {
    pub slot: String,
    pub item_id: u32,
    pub item_level: Option<u32>,
    pub encoded_item: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SetOverrides {
    pub gear: Vec<OverrideGearItem>,
    pub talents: Option<String>,
    pub race: Option<String>,
    pub other: Vec<String>,
}

impl SetOverrides {
    pub fn is_empty(&self) -> bool {
        self.gear.is_empty()
            && self.talents.is_none()
            && self.race.is_none()
            && self.other.is_empty()
    }
}

#[derive(Clone, Debug)]
pub struct SetResult {
    pub name: String,
    pub mean: f64,
    /// Standard error of the mean, `stddev / sqrt(iterations)` as in `shared/lib/report.py`.
    pub err: f64,
    pub iterations: u64,
    pub overrides: Option<SetOverrides>,
}

#[derive(Clone, Debug)]
pub struct Stage {
    pub fight_style: String,
    pub targets: u32,
    pub player: String,
    pub spec: String,
    pub talents: String,
    pub mean: f64,
    pub err: f64,
    pub gear: Vec<GearItem>,
    pub sets: Vec<SetResult>,
    pub simc_version: String,
    pub scale_factors: BTreeMap<String, f64>,
}

impl Stage {
    /// Infers the canonical fight-style `Tag` from `fight_style` and `targets`.
    pub fn infer_tag(&self) -> Tag {
        infer_tag(&self.fight_style, self.targets)
    }
}

/// Maps a SimC / Raidbots fight style string and target count to a canonical `Tag`.
pub fn infer_tag(fight_style: &str, targets: u32) -> Tag {
    let fs = fight_style.trim().to_ascii_lowercase();
    if fs.contains("dungeonroute") || fs == "route" {
        Tag::Route
    } else if fs.contains("dungeonslice") || fs == "slice" {
        Tag::Slice
    } else if targets >= 8 {
        Tag::T8
    } else if targets >= 4 {
        Tag::T5
    } else if targets == 3 {
        Tag::T3
    } else if targets == 2 {
        Tag::T2
    } else {
        Tag::T1
    }
}

/// Extracts a lowercase WoW class folder slug (e.g. `"rogue"`, `"deathknight"`) from a
/// SimC specialization string like `"Subtlety Rogue"` or `"Unholy Death Knight"`.
pub fn infer_class_slug(spec: &str) -> Option<&'static str> {
    let s = spec.trim().to_ascii_lowercase();
    for (suffix, slug) in [
        ("death knight", "deathknight"),
        ("deathknight", "deathknight"),
        ("demon hunter", "demonhunter"),
        ("demonhunter", "demonhunter"),
        ("hunter", "hunter"),
        ("rogue", "rogue"),
        ("shaman", "shaman"),
        ("druid", "druid"),
        ("warlock", "warlock"),
        ("mage", "mage"),
        ("priest", "priest"),
        ("monk", "monk"),
        ("paladin", "paladin"),
        ("warrior", "warrior"),
        ("evoker", "evoker"),
    ] {
        if s.ends_with(suffix) {
            return Some(slug);
        }
    }
    None
}

#[derive(Deserialize)]
struct Root {
    #[serde(default)]
    version: String,
    sim: Sim,
}
#[derive(Deserialize)]
struct Sim {
    #[serde(default)]
    options: Options,
    players: Vec<Player>,
    #[serde(default)]
    profilesets: Option<Profilesets>,
}
#[derive(Deserialize, Default)]
struct Options {
    #[serde(default)]
    fight_style: String,
    #[serde(default)]
    desired_targets: Option<serde_json::Value>,
}
#[derive(Deserialize)]
struct Player {
    name: String,
    #[serde(default)]
    specialization: String,
    #[serde(default)]
    talents: Option<serde_json::Value>,
    #[serde(default)]
    collected_data: Collected,
    #[serde(default)]
    gear: BTreeMap<String, JGear>,
    #[serde(default)]
    scale_factors: BTreeMap<String, f64>,
}
#[derive(Deserialize, Default)]
struct Collected {
    #[serde(default)]
    dps: Dps,
}
#[derive(Deserialize, Default)]
struct Dps {
    #[serde(default)]
    mean: f64,
    #[serde(default)]
    mean_std_dev: f64,
    #[serde(default)]
    std_dev: f64,
    #[serde(default)]
    count: u64,
}
#[derive(Deserialize)]
struct JGear {
    #[serde(default)]
    name: String,
    #[serde(default)]
    encoded_item: String,
    #[serde(default)]
    ilevel: u32,
}
#[derive(Deserialize)]
struct Profilesets {
    #[serde(default)]
    results: Vec<JSet>,
}
#[derive(Deserialize)]
struct JSet {
    name: String,
    mean: f64,
    #[serde(default)]
    stddev: f64,
    #[serde(default)]
    iterations: u64,
    #[serde(default)]
    mean_std_dev: f64,
    #[serde(default)]
    mean_stddev: f64,
    #[serde(default)]
    overrides: Option<serde_json::Value>,
}

fn parse_set_overrides(val: &serde_json::Value) -> Option<SetOverrides> {
    let mut out = SetOverrides::default();
    match val {
        serde_json::Value::Object(map) => {
            if let Some(gear) = map.get("gear").and_then(|v| v.as_object()) {
                for (raw_slot, item_val) in gear {
                    let slot = crate::simc_input::norm_slot(raw_slot);
                    if !crate::simc_input::is_slot(&slot) {
                        continue;
                    }
                    if let Some(obj) = item_val.as_object() {
                        let encoded_item = obj
                            .get("encoded_item")
                            .and_then(|v| v.as_str())
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty());
                        let mut item_id = obj
                            .get("item_id")
                            .or_else(|| obj.get("id"))
                            .and_then(|v| {
                                v.as_u64()
                                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                            })
                            .unwrap_or(0) as u32;
                        let mut item_level = obj
                            .get("item_level")
                            .or_else(|| obj.get("ilevel"))
                            .and_then(|v| {
                                v.as_u64()
                                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                            })
                            .filter(|&l| l > 0)
                            .map(|l| l as u32);
                        if let Some(enc) = encoded_item.as_deref() {
                            let tail = enc.split_once(',').map(|(_, t)| t).unwrap_or(enc);
                            if let Some(parsed) =
                                crate::simc_input::parse_item_line(&format!("{slot}=,{tail}"))
                            {
                                if item_id == 0 {
                                    item_id = parsed.id;
                                }
                                if item_level.is_none() {
                                    item_level = parsed.ilevel;
                                }
                            }
                        }
                        if item_id > 0 {
                            out.gear.push(OverrideGearItem {
                                slot,
                                item_id,
                                item_level,
                                encoded_item,
                            });
                        }
                    } else if let Some(s) = item_val.as_str() {
                        let line = if s.contains('=') && s.starts_with(&slot) {
                            s.to_string()
                        } else {
                            format!("{slot}={s}")
                        };
                        if let Some(parsed) = crate::simc_input::parse_item_line(&line) {
                            out.gear.push(OverrideGearItem {
                                slot: parsed.slot,
                                item_id: parsed.id,
                                item_level: parsed.ilevel,
                                encoded_item: Some(parsed.raw),
                            });
                        }
                    }
                }
            }
            if let Some(t) = map
                .get("talents")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                out.talents = Some(t.to_string());
            }
            if let Some(r) = map
                .get("race")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                out.race = Some(r.to_string());
            }
        }
        serde_json::Value::Array(arr) => {
            for entry in arr {
                let Some(s) = entry.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    continue;
                };
                if let Some(item) = crate::simc_input::parse_item_line(s) {
                    out.gear.push(OverrideGearItem {
                        slot: item.slot,
                        item_id: item.id,
                        item_level: item.ilevel,
                        encoded_item: Some(item.raw),
                    });
                } else if let Some(t) = s
                    .strip_prefix("talents=")
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                {
                    out.talents = Some(t.to_string());
                } else if let Some(r) = s
                    .strip_prefix("race=")
                    .map(str::trim)
                    .filter(|r| !r.is_empty())
                {
                    out.race = Some(r.to_string());
                } else {
                    out.other.push(s.to_string());
                }
            }
        }
        _ => {}
    }
    (!out.is_empty()).then_some(out)
}

pub fn read_stage(path: &Path) -> Result<Stage, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    parse_stage(&text).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn parse_stage(text: &str) -> Result<Stage, String> {
    let root: Root = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let p = root
        .sim
        .players
        .into_iter()
        .next()
        .ok_or("no player in the sim")?;
    let targets = match root.sim.options.desired_targets {
        Some(serde_json::Value::Number(n)) => n.as_u64().unwrap_or(1) as u32,
        Some(serde_json::Value::String(s)) => s.parse().unwrap_or(1),
        _ => 1,
    };
    let talents = match p.talents {
        Some(serde_json::Value::String(s)) => s,
        _ => String::new(),
    };
    let base_err = if p.collected_data.dps.mean_std_dev > 0.0 {
        p.collected_data.dps.mean_std_dev
    } else if p.collected_data.dps.count > 0 && p.collected_data.dps.std_dev > 0.0 {
        p.collected_data.dps.std_dev / (p.collected_data.dps.count as f64).sqrt()
    } else {
        0.0
    };
    let sets = root
        .sim
        .profilesets
        .map(|ps| ps.results)
        .unwrap_or_default()
        .into_iter()
        .map(|r| {
            let err = if r.iterations > 0 && r.stddev > 0.0 {
                r.stddev / (r.iterations as f64).sqrt()
            } else if r.mean_std_dev > 0.0 {
                r.mean_std_dev
            } else if r.mean_stddev > 0.0 {
                r.mean_stddev
            } else {
                0.0
            };
            let overrides = r.overrides.as_ref().and_then(parse_set_overrides);
            SetResult {
                err,
                name: r.name,
                mean: r.mean,
                iterations: r.iterations,
                overrides,
            }
        })
        .collect();
    Ok(Stage {
        fight_style: root.sim.options.fight_style,
        targets,
        player: p.name,
        spec: p.specialization,
        talents,
        mean: p.collected_data.dps.mean,
        err: base_err,
        gear: p
            .gear
            .into_iter()
            .map(|(slot, g)| GearItem {
                slot,
                name: g.name,
                encoded: g.encoded_item,
                ilevel: g.ilevel,
            })
            .collect(),
        sets,
        simc_version: root.version,
        scale_factors: p.scale_factors,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infers_all_stage_tags_including_cleave_2t_3t() {
        assert_eq!(infer_tag("Patchwerk", 1), Tag::T1);
        assert_eq!(infer_tag("Patchwerk", 2), Tag::T2);
        assert_eq!(infer_tag("Patchwerk", 3), Tag::T3);
        assert_eq!(infer_tag("Patchwerk", 5), Tag::T5);
        assert_eq!(infer_tag("Patchwerk", 8), Tag::T8);
        assert_eq!(infer_tag("DungeonRoute", 1), Tag::Route);
        assert_eq!(infer_tag("DungeonSlice", 1), Tag::Slice);
        assert_eq!(Tag::parse("2t"), Some(Tag::T2));
        assert_eq!(Tag::parse("3t"), Some(Tag::T3));
        assert_eq!(Tag::T2.short(), "2T");
        assert_eq!(Tag::T2.long(), "2 Target");
        assert_eq!(Tag::T3.short(), "3T");
        assert_eq!(Tag::T3.long(), "3 Target");
    }

    #[test]
    fn sim14_parses_missing_dps_without_failing() {
        let json = r#"{
            "version": "1210-01",
            "sim": {
                "options": { "fight_style": "Patchwerk", "desired_targets": 2 },
                "players": [{
                    "name": "Healer",
                    "specialization": "Restoration Druid",
                    "collected_data": {}
                }]
            }
        }"#;
        let st = parse_stage(json).unwrap();
        assert_eq!(st.infer_tag(), Tag::T2);
        assert_eq!(st.mean, 0.0);
        assert_eq!(st.err, 0.0);
    }

    #[test]
    fn infers_class_slugs_for_multi_word_classes() {
        assert_eq!(infer_class_slug("Subtlety Rogue"), Some("rogue"));
        assert_eq!(infer_class_slug("Unholy Death Knight"), Some("deathknight"));
        assert_eq!(infer_class_slug("Havoc Demon Hunter"), Some("demonhunter"));
        assert_eq!(infer_class_slug("Augmentation Evoker"), Some("evoker"));
        assert_eq!(infer_class_slug("Unknown"), None);
    }

    #[test]
    fn parses_scale_factors_and_both_mean_stddev_spellings_and_overrides() {
        let json = r#"{
            "version": "1210-01",
            "sim": {
                "options": { "fight_style": "Patchwerk", "desired_targets": "5" },
                "players": [{
                    "name": "Testchar",
                    "specialization": "Marksmanship Hunter",
                    "collected_data": { "dps": { "mean": 200000.0, "std_dev": 1000.0, "count": 100 } },
                    "scale_factors": { "Crit": 12.5, "Haste": 10.2 }
                }],
                "profilesets": {
                    "results": [
                        {
                            "name": "opt_raidbots",
                            "mean": 205000.0,
                            "mean_std_dev": 50.0,
                            "overrides": {
                                "gear": {
                                    "head": { "item_id": 271510, "item_level": 334 }
                                }
                            }
                        },
                        {
                            "name": "opt_upstream",
                            "mean": 206000.0,
                            "mean_stddev": 62.5,
                            "overrides": {
                                "talents": "CUQA5HmDzx68KWyrW"
                            }
                        }
                    ]
                }
            }
        }"#;
        let st = parse_stage(json).unwrap();
        assert_eq!(st.infer_tag(), Tag::T5);
        assert!((st.err - 100.0).abs() < 0.01);
        assert_eq!(st.scale_factors.get("Crit"), Some(&12.5));
        assert!((st.sets[0].err - 50.0).abs() < 0.01);
        assert!((st.sets[1].err - 62.5).abs() < 0.01);
        let ovr0 = st.sets[0].overrides.as_ref().unwrap();
        assert_eq!(ovr0.gear.len(), 1);
        assert_eq!(ovr0.gear[0].slot, "head");
        assert_eq!(ovr0.gear[0].item_id, 271510);
        assert_eq!(ovr0.gear[0].item_level, Some(334));
        let ovr1 = st.sets[1].overrides.as_ref().unwrap();
        assert_eq!(ovr1.talents.as_deref(), Some("CUQA5HmDzx68KWyrW"));
    }
}
