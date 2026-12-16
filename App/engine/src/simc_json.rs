//! Reads one SimC JSON2 stage file: the baseline actor and its profileset results.
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

/// A fight-style stage. File names end in `_<tag>.json` (legacy) or are `<tag>.json` (runs).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Tag {
    T1,
    T5,
    T8,
    Route,
    Slice,
}

impl Tag {
    pub const ALL: [Tag; 5] = [Tag::T1, Tag::T5, Tag::T8, Tag::Route, Tag::Slice];

    pub fn parse(s: &str) -> Option<Tag> {
        match s {
            "1t" => Some(Tag::T1),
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
            Tag::T5 => "5T",
            Tag::T8 => "8T",
            Tag::Route => "M+",
            Tag::Slice => "M+",
        }
    }
    pub fn long(self) -> &'static str {
        match self {
            Tag::T1 => "1 Target",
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

#[derive(Clone, Debug)]
pub struct SetResult {
    pub name: String,
    pub mean: f64,
    /// Standard error of the mean, `stddev / sqrt(iterations)` as in `shared/lib/report.py`.
    pub err: f64,
    pub iterations: u64,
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
}

#[derive(Deserialize)]
struct Root {
    #[serde(default)]
    version: String,
    sim: Sim,
}
#[derive(Deserialize)]
struct Sim {
    options: Options,
    players: Vec<Player>,
    #[serde(default)]
    profilesets: Option<Profilesets>,
}
#[derive(Deserialize)]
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
    collected_data: Collected,
    #[serde(default)]
    gear: BTreeMap<String, JGear>,
}
#[derive(Deserialize)]
struct Collected {
    dps: Dps,
}
#[derive(Deserialize)]
struct Dps {
    mean: f64,
    #[serde(default)]
    mean_std_dev: f64,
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
    let sets = root
        .sim
        .profilesets
        .map(|ps| ps.results)
        .unwrap_or_default()
        .into_iter()
        .map(|r| SetResult {
            err: if r.iterations > 0 {
                r.stddev / (r.iterations as f64).sqrt()
            } else {
                0.0
            },
            name: r.name,
            mean: r.mean,
            iterations: r.iterations,
        })
        .collect();
    Ok(Stage {
        fight_style: root.sim.options.fight_style,
        targets,
        player: p.name,
        spec: p.specialization,
        talents,
        mean: p.collected_data.dps.mean,
        err: p.collected_data.dps.mean_std_dev,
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
    })
}
