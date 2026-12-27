//! Headless Weekly Plan engine: Mistcrest currency balances (`3442`–`3446`),
//! Raidbots `rb_bonuses.json` upgrade-track decoding (`seasonId: 37`), M+ dungeon EV ranking
//! with strict loot-pool intersection and `NOISE_SIGMAS = 2.0` (`real_gain()`) filtering,
//! and shared helpers. Zero UI and zero network access.
use crate::items::SourceKind;
use crate::rank::{self, Baseline, Delta, Focus, Origin, Report};
use crate::runs::{MetaEntry, Run, read_meta};
use crate::simc_json::{Stage, Tag};
use crate::simc_profile::{BagItem, ParsedSimc, parse_simc_text};
use crate::wow::{self, FNV1A_64_OFFSET, fnv1a_64_update};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::Path;

/// Midnight Season 2 Mistcrest currency IDs (`seasonId: 37`, zero Valorstones).
pub const CURRENCY_ADVENTURER_MISTCREST: u32 = 3442;
pub const CURRENCY_VETERAN_MISTCREST: u32 = 3443;
pub const CURRENCY_CHAMPION_MISTCREST: u32 = 3444;
pub const CURRENCY_HERO_MISTCREST: u32 = 3445;
pub const CURRENCY_MYTH_MISTCREST: u32 = 3446;

/// Ordered Mistcrest currency definitions `(currency_id, short_label, full_name)`.
pub const MISTCREST_DEFS: [(u32, &str, &str); 5] = [
    (
        CURRENCY_ADVENTURER_MISTCREST,
        "Adventurer",
        "Adventurer Mistcrest",
    ),
    (CURRENCY_VETERAN_MISTCREST, "Veteran", "Veteran Mistcrest"),
    (
        CURRENCY_CHAMPION_MISTCREST,
        "Champion",
        "Champion Mistcrest",
    ),
    (CURRENCY_HERO_MISTCREST, "Hero", "Hero Mistcrest"),
    (CURRENCY_MYTH_MISTCREST, "Myth", "Myth Mistcrest"),
];

/// Returns the canonical Mistcrest currency display name for IDs `3442..=3446`.
pub fn mistcrest_name(currency_id: u32) -> Option<&'static str> {
    MISTCREST_DEFS
        .iter()
        .find(|(id, _, _)| *id == currency_id)
        .map(|(_, _, name)| *name)
}

/// Per-character Midnight Season 2 Mistcrest currency balances (all 5 tiers, zero Valorstones).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MistcrestBalances {
    pub adventurer: u32,
    pub veteran: u32,
    pub champion: u32,
    pub hero: u32,
    pub myth: u32,
}

impl MistcrestBalances {
    /// Reads the balance for a Mistcrest currency ID (`3442..=3446`), returning `None` for other IDs.
    pub fn get(&self, currency_id: u32) -> Option<u32> {
        match currency_id {
            CURRENCY_ADVENTURER_MISTCREST => Some(self.adventurer),
            CURRENCY_VETERAN_MISTCREST => Some(self.veteran),
            CURRENCY_CHAMPION_MISTCREST => Some(self.champion),
            CURRENCY_HERO_MISTCREST => Some(self.hero),
            CURRENCY_MYTH_MISTCREST => Some(self.myth),
            _ => None,
        }
    }

    /// Mutable access to a Mistcrest currency ID (`3442..=3446`).
    pub fn get_mut(&mut self, currency_id: u32) -> Option<&mut u32> {
        match currency_id {
            CURRENCY_ADVENTURER_MISTCREST => Some(&mut self.adventurer),
            CURRENCY_VETERAN_MISTCREST => Some(&mut self.veteran),
            CURRENCY_CHAMPION_MISTCREST => Some(&mut self.champion),
            CURRENCY_HERO_MISTCREST => Some(&mut self.hero),
            CURRENCY_MYTH_MISTCREST => Some(&mut self.myth),
            _ => None,
        }
    }

    /// Sets the balance for a Mistcrest currency ID (`3442..=3446`), returning `true` if recognized.
    pub fn set(&mut self, currency_id: u32, qty: u32) -> bool {
        if let Some(slot) = self.get_mut(currency_id) {
            *slot = qty;
            true
        } else {
            false
        }
    }

    /// Parses SimulationCraft v12.1.7-01 `# upgrade_currencies=c:<id>:<qty>/...` values into
    /// `MistcrestBalances`, matching Mistcrest IDs `3442`–`3446` and ignoring item entries (`i:...`)
    /// or unrelated currencies. Returns `None` if no Mistcrest currency token was found.
    pub fn parse_upgrade_currencies(raw: &str) -> Option<Self> {
        let mut out = Self::default();
        let mut matched_any = false;
        for token in raw.trim().split('/') {
            let mut parts = token.trim().split(':');
            let Some(kind) = parts.next() else {
                continue;
            };
            if !kind.eq_ignore_ascii_case("c") {
                continue;
            }
            let (Some(id_str), Some(qty_str)) = (parts.next(), parts.next()) else {
                continue;
            };
            if parts.next().is_some() {
                continue;
            }
            let (Ok(id), Ok(qty)) = (id_str.parse::<u32>(), qty_str.parse::<u32>()) else {
                continue;
            };
            if out.set(id, qty) {
                matched_any = true;
            }
        }
        matched_any.then_some(out)
    }
}

/// Computes normalized real DPS per `20` Mistcrests spent, strictly guarding `cost == 0` and
/// non-positive `real_gain`.
pub fn real_dps_per_20(real_gain: f64, cost: u32) -> f64 {
    if cost == 0 || !real_gain.is_finite() || real_gain <= 0.0 {
        0.0
    } else {
        real_gain * (20.0 / f64::from(cost))
    }
}

/// Returns the confirmed real DPS gain above `NOISE_SIGMAS = 2.0` (`Delta::real_gain()`),
/// or `0.0` for within-noise, zero, negative, or missing deltas (`DN3`, `WP-F7`).
pub fn real_gain_dps(delta: Option<Delta>) -> f64 {
    match delta {
        Some(d) if d.real_gain() && d.dps.is_finite() && d.dps > 0.0 => d.dps,
        _ => 0.0,
    }
}

/// Returns `true` when `delta` has a positive raw DPS gain that fails `NOISE_SIGMAS = 2.0`.
pub fn is_within_sim_noise(delta: Option<Delta>) -> bool {
    match delta {
        Some(d) => !d.real_gain() && d.dps.is_finite() && d.dps > 0.0,
        None => false,
    }
}

/// Current schema version for `weekly_plan.json` persistence (`WP-N2`).
pub const WEEKLY_PLAN_STORE_VERSION: u32 = 1;
/// Current schema version for saved `Vault/result.json` and `Crests/result.json` (`WP-F8`).
pub const WEEKLY_PLAN_RESULT_VERSION: u32 = 1;

/// Per-character persistent Weekly Plan preferences (`<app_data>/weekly_plan.json`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CharacterWeeklyState {
    pub mistcrests_override: Option<MistcrestBalances>,
    pub loot_spec_override: Option<String>,
    pub manual_vault_text: String,
}

/// Root persistent Weekly Plan store (`<app_data>/weekly_plan.json`).
/// Implements manual `Default` returning `version: 1` (`WP-N2`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WeeklyPlanStore {
    pub version: u32,
    #[serde(default)]
    pub characters: BTreeMap<String, CharacterWeeklyState>,
}

impl Default for WeeklyPlanStore {
    fn default() -> Self {
        Self {
            version: WEEKLY_PLAN_STORE_VERSION,
            characters: BTreeMap::new(),
        }
    }
}

/// Which isolated Weekly Plan helper sim produced a result (`WP-F8`, `WP-N9`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum WeeklyPlanSimKind {
    Vault,
    Crests,
}

impl WeeklyPlanSimKind {
    /// House Rule 7 capitalized subfolder name under `<app_data>/WeeklyPlan/<char_key>/`.
    pub fn folder_name(self) -> &'static str {
        match self {
            WeeklyPlanSimKind::Vault => "Vault",
            WeeklyPlanSimKind::Crests => "Crests",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            WeeklyPlanSimKind::Vault => "Great Vault",
            WeeklyPlanSimKind::Crests => "Crest Upgrades",
        }
    }
}

/// A Great Vault choice that could not be legally simulated (`WP-F6`, `DN1`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedVaultChoice {
    pub name: String,
    pub slot: String,
    pub item_id: u32,
    pub reason: String,
}

/// Mistcrest affordability and signal status for a Crest Upgrade entry (`WP-F7`, `WP-N8`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CrestAllocationStatus {
    AffordableNow,
    SaveNext { short_by: u32 },
    WithinSimNoise,
    NoUpgrade,
}

/// One scored entry in a saved `WeeklyPlanSimResult` (`WP-F8`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WeeklyPlanEntry {
    pub label: String,
    pub slot: String,
    pub item_id: u32,
    pub delta_dps: f64,
    pub sigma: f64,
    pub real_gain: f64,
    pub cost: u32,
    pub currency_id: u32,
    #[serde(default)]
    pub allocation: Option<CrestAllocationStatus>,
}

/// Versioned JSON schema saved atomically to `<app_data>/WeeklyPlan/<char_key>/{Vault,Crests}/result.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WeeklyPlanSimResult {
    pub version: u32,
    pub kind: WeeklyPlanSimKind,
    pub char_key: String,
    pub generated_at_ymd: String,
    pub focus: String,
    /// Deterministic FNV-1a fingerprint of the profile, inputs (Vault choices or equipped combat
    /// gear with bonus IDs), and active `focus` used to detect stale results (`F2`).
    #[serde(default)]
    pub input_fingerprint: String,
    #[serde(default)]
    pub simc_version: Option<String>,
    #[serde(default)]
    pub loot_spec: Option<String>,
    #[serde(default)]
    pub skipped_choices: Vec<SkippedVaultChoice>,
    #[serde(default)]
    pub entries: Vec<WeeklyPlanEntry>,
}

fn hash_str_field(h: u64, tag: &[u8], val: &str) -> u64 {
    let h = fnv1a_64_update(h, tag);
    let h = fnv1a_64_update(h, b"=");
    let h = fnv1a_64_update(h, val.as_bytes());
    fnv1a_64_update(h, b"\n")
}

/// Deterministic fingerprint for Great Vault results covering profile baseline (class/spec/talents
/// and equipped gear), all Vault choices, and active `focus` (`F2`).
pub fn vault_input_fingerprint(
    parsed: &ParsedSimc,
    vault_items: &[BagItem],
    focus: Focus,
) -> String {
    let mut h = FNV1A_64_OFFSET;
    h = hash_str_field(h, b"kind", "vault");
    h = hash_str_field(h, b"focus", focus_slug(focus));
    h = hash_str_field(h, b"class", &parsed.class_token);
    h = hash_str_field(h, b"spec", &parsed.spec);
    h = hash_str_field(h, b"talents", parsed.talents.as_deref().unwrap_or(""));

    let mut eq_lines: Vec<String> = parsed
        .equipped_items
        .iter()
        .map(|it| it.to_simc_line())
        .collect();
    eq_lines.sort();
    for line in &eq_lines {
        h = hash_str_field(h, b"eq", line);
    }

    let mut v_lines: Vec<String> = vault_items
        .iter()
        .map(|v| format!("{}|ilvl={}", v.item.to_simc_line(), v.ilevel.unwrap_or(0)))
        .collect();
    v_lines.sort();
    for line in &v_lines {
        h = hash_str_field(h, b"vault", line);
    }

    format!("v1:{h:016x}")
}

/// Deterministic fingerprint for Crest Upgrade results covering profile baseline (class/spec/talents),
/// equipped combat items with their bonus IDs/ilvls/enchants/gems, and active `focus` (`F2`).
pub fn crest_input_fingerprint(parsed: &ParsedSimc, focus: Focus) -> String {
    let mut h = FNV1A_64_OFFSET;
    h = hash_str_field(h, b"kind", "crests");
    h = hash_str_field(h, b"focus", focus_slug(focus));
    h = hash_str_field(h, b"class", &parsed.class_token);
    h = hash_str_field(h, b"spec", &parsed.spec);
    h = hash_str_field(h, b"talents", parsed.talents.as_deref().unwrap_or(""));

    let mut eq_lines: Vec<String> = parsed
        .equipped_items
        .iter()
        .filter(|it| crate::simc_input::is_slot(&it.slot))
        .map(|it| it.to_simc_line())
        .collect();
    eq_lines.sort();
    for line in &eq_lines {
        h = hash_str_field(h, b"eq", line);
    }

    format!("v1:{h:016x}")
}

/// Returns `true` iff `result` carries a non-empty `input_fingerprint` matching `expected` (`F2`).
pub fn result_matches_fingerprint(result: &WeeklyPlanSimResult, expected: &str) -> bool {
    !result.input_fingerprint.is_empty() && result.input_fingerprint == expected
}

/// Profileset descriptor supplied when turning SimC stage outputs into a `WeeklyPlanSimResult`.
#[derive(Clone, Debug)]
pub struct WeeklyPlanProfilesetSpec {
    pub profileset_name: String,
    pub label: String,
    pub slot: String,
    pub item_id: u32,
    pub cost: u32,
    pub currency_id: u32,
}

/// Converts Focus into canonical string stored inside `WeeklyPlanSimResult::focus`.
pub fn focus_slug(focus: Focus) -> &'static str {
    match focus {
        Focus::MPlus => "m+",
        Focus::Raid => "raid",
        Focus::Both => "both",
    }
}

/// Scores SimC stage outputs for a Vault or Crest batch strictly using `NOISE_SIGMAS = 2.0`
/// (`Delta::real_gain()`) and produces a typed `WeeklyPlanSimResult` (`WP-F7`, `WP-F8`, `DN3`, `F2`).
#[allow(clippy::too_many_arguments)]
pub fn build_weekly_plan_sim_result(
    kind: WeeklyPlanSimKind,
    char_key: String,
    generated_at_ymd: String,
    focus: Focus,
    input_fingerprint: String,
    simc_version: Option<String>,
    loot_spec: Option<String>,
    skipped_choices: Vec<SkippedVaultChoice>,
    specs: &[WeeklyPlanProfilesetSpec],
    stages: &BTreeMap<Tag, Stage>,
) -> WeeklyPlanSimResult {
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
    let rank_stages = rank::ranking_stages(&baselines, focus);

    let mut stage_sets: HashMap<(Tag, &str), (f64, f64)> = HashMap::new();
    for (tag, st) in stages {
        for set in &st.sets {
            stage_sets.insert((*tag, set.name.as_str()), (set.mean, set.err));
        }
    }

    let mut entries = Vec::with_capacity(specs.len());
    for spec in specs {
        let mut deltas: BTreeMap<Tag, Delta> = BTreeMap::new();
        for (tag, b) in &baselines {
            if !b.mean.is_finite() || b.mean <= 0.0 || !b.err.is_finite() {
                continue;
            }
            if let Some(&(mean, err)) = stage_sets.get(&(*tag, spec.profileset_name.as_str())) {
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
        let scored = rank::score_with_stages(&deltas, rank_stages);
        let delta_dps = scored
            .map(|d| if d.dps.is_finite() { d.dps } else { 0.0 })
            .unwrap_or(0.0);
        let sigma = scored
            .map(|d| if d.err.is_finite() { d.err } else { 0.0 })
            .unwrap_or(0.0);
        let real_gain = real_gain_dps(scored);

        entries.push(WeeklyPlanEntry {
            label: spec.label.clone(),
            slot: spec.slot.clone(),
            item_id: spec.item_id,
            delta_dps,
            sigma,
            real_gain,
            cost: spec.cost,
            currency_id: spec.currency_id,
            allocation: None,
        });
    }

    WeeklyPlanSimResult {
        version: WEEKLY_PLAN_RESULT_VERSION,
        kind,
        char_key,
        generated_at_ymd,
        focus: focus_slug(focus).to_string(),
        input_fingerprint,
        simc_version,
        loot_spec,
        skipped_choices,
        entries,
    }
}

/// Top-level Great Vault decision (`WP-F6`, `WP-F7`, `DN1`).
#[derive(Clone, Debug, PartialEq)]
pub enum VaultVerdict {
    /// Zero Vault choices were evaluated and none were skipped (`DN1`: never emit `TakeTokens`).
    NoChoices,
    /// Best Vault choice has a confirmed real gain above `NOISE_SIGMAS = 2.0`.
    Winner {
        entry: WeeklyPlanEntry,
        runner_up_gap_dps: Option<f64>,
    },
    /// All Vault choices were legally simulated (zero skipped) and every one has `real_gain <= 0.0`.
    TakeTokens,
    /// No simulated choice beat noise, AND one or more choices were skipped (`TakeTokens` suppressed).
    InconclusiveWithSkipped,
}

fn entry_noise_rank(entry: &WeeklyPlanEntry) -> u8 {
    if entry.real_gain > 0.0 {
        0
    } else if entry.delta_dps > 0.0 {
        1
    } else {
        2
    }
}

/// Evaluates a saved Great Vault simulation result, sorting confirmed real gains first,
/// within-sim-noise entries second, and downgrades last (`WP-F6`, `WP-F7`, `DN1`).
pub fn evaluate_vault_result(result: &WeeklyPlanSimResult) -> (VaultVerdict, Vec<WeeklyPlanEntry>) {
    let mut sorted = result.entries.clone();
    sorted.sort_by(|a, b| {
        entry_noise_rank(a)
            .cmp(&entry_noise_rank(b))
            .then_with(|| b.real_gain.total_cmp(&a.real_gain))
            .then_with(|| b.delta_dps.total_cmp(&a.delta_dps))
            .then_with(|| a.slot.cmp(&b.slot))
            .then_with(|| a.item_id.cmp(&b.item_id))
            .then_with(|| a.label.cmp(&b.label))
    });

    if sorted.is_empty() && result.skipped_choices.is_empty() {
        return (VaultVerdict::NoChoices, sorted);
    }

    if let Some(best) = sorted.first()
        && best.real_gain > 0.0
    {
        let runner_up_gap_dps = sorted
            .get(1)
            .filter(|second| second.real_gain > 0.0)
            .map(|second| best.real_gain - second.real_gain);
        return (
            VaultVerdict::Winner {
                entry: best.clone(),
                runner_up_gap_dps,
            },
            sorted,
        );
    }

    if !result.skipped_choices.is_empty() {
        return (VaultVerdict::InconclusiveWithSkipped, sorted);
    }

    (VaultVerdict::TakeTokens, sorted)
}

/// One ranked Crest Upgrade row with live Mistcrest affordability (`WP-F7`, `WP-N8`).
#[derive(Clone, Debug, PartialEq)]
pub struct RankedCrestUpgrade {
    pub entry: WeeklyPlanEntry,
    pub real_dps_per_20: f64,
    pub status: CrestAllocationStatus,
}

/// Ranked Crest Upgrade allocation plan and unallocated remainder after `+1` rank (`WP-N8`).
#[derive(Clone, Debug, PartialEq)]
pub struct CrestAllocationPlan {
    pub rows: Vec<RankedCrestUpgrade>,
    pub starting_balances: MistcrestBalances,
    pub remaining_balances: MistcrestBalances,
}

/// Allocates current Mistcrest balances across simulated `+1`-rank Crest Upgrade entries.
///
/// - Ranks confirmed real gains (`real_gain > 0` and `cost > 0`) by `real_dps_per_20` descending.
/// - NEVER allocates Mistcrests to `delta_dps <= 0`, within-sim-noise rows, or `cost == 0`.
/// - Sorts `"Within sim noise"` strictly AFTER confirmed real gains (`WP-F7`).
/// - Reports exact remaining unallocated balances after `+1` rank (`WP-N8`).
pub fn allocate_crest_upgrades(
    entries: &[WeeklyPlanEntry],
    balances: MistcrestBalances,
) -> CrestAllocationPlan {
    let mut ordered: Vec<(WeeklyPlanEntry, f64, u8)> = entries
        .iter()
        .cloned()
        .map(|e| {
            let per20 = real_dps_per_20(e.real_gain, e.cost);
            let rank = if e.real_gain > 0.0 && e.cost > 0 {
                0
            } else if e.delta_dps > 0.0 {
                1
            } else {
                2
            };
            (e, per20, rank)
        })
        .collect();

    ordered.sort_by(|a, b| {
        a.2.cmp(&b.2)
            .then_with(|| b.1.total_cmp(&a.1))
            .then_with(|| b.0.real_gain.total_cmp(&a.0.real_gain))
            .then_with(|| b.0.delta_dps.total_cmp(&a.0.delta_dps))
            .then_with(|| a.0.slot.cmp(&b.0.slot))
            .then_with(|| a.0.item_id.cmp(&b.0.item_id))
    });

    let mut working = balances;
    let mut rows = Vec::with_capacity(ordered.len());
    for (mut entry, per20, rank) in ordered {
        let status = match rank {
            0 => {
                let avail = working.get(entry.currency_id).unwrap_or(0);
                if avail >= entry.cost {
                    working.set(entry.currency_id, avail - entry.cost);
                    CrestAllocationStatus::AffordableNow
                } else {
                    CrestAllocationStatus::SaveNext {
                        short_by: entry.cost - avail,
                    }
                }
            }
            1 => CrestAllocationStatus::WithinSimNoise,
            _ => CrestAllocationStatus::NoUpgrade,
        };
        entry.allocation = Some(status);
        rows.push(RankedCrestUpgrade {
            entry,
            real_dps_per_20: per20,
            status,
        });
    }

    CrestAllocationPlan {
        rows,
        starting_balances: balances,
        remaining_balances: working,
    }
}

/// Metadata derived from a Droptimizer run (`meta.json` `kind == "drop"`, `MetaEntry.ilvl`,
/// and the run's `.simc` / report spec per `DN4`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DroptimizerRunInfo {
    pub run_id: String,
    pub drop_ilvl: Option<u32>,
    pub simmed_spec: Option<String>,
}

/// Whether M+ ranking had full Raidbots pool denominators or fell back to Top Gain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MplusRankingMode {
    ExpectedValue,
    TopGainFallback,
}

/// Signal classification for a ranked row or dungeon.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GainNoiseStatus {
    RealGain,
    WithinSimNoise,
    NoUpgrade,
}

impl GainNoiseStatus {
    pub fn label(self) -> &'static str {
        match self {
            GainNoiseStatus::RealGain => "Real gain",
            GainNoiseStatus::WithinSimNoise => "Within sim noise",
            GainNoiseStatus::NoUpgrade => "No upgrade",
        }
    }

    pub(crate) fn sort_rank(self) -> u8 {
        match self {
            GainNoiseStatus::RealGain => 0,
            GainNoiseStatus::WithinSimNoise => 1,
            GainNoiseStatus::NoUpgrade => 2,
        }
    }
}

/// One ranked Mythic+ dungeon row in the Weekly Plan table.
#[derive(Clone, Debug, PartialEq)]
pub struct MplusDungeonRow {
    pub dungeon: String,
    /// `0.40 * sum_{item_id in pools[d]}(g_i) / N_pool(d)` (`0.0` in `TopGainFallback`).
    pub ev_per_run: f64,
    /// `0.40 * k(d) / N_pool(d)` strictly in `[0.0, 0.40]` (`0.0` in `TopGainFallback`).
    pub any_upgrade_chance: f64,
    /// Best confirmed real DPS gain, or best positive raw gain when only within-noise items exist.
    pub top_gain_dps: f64,
    /// Best confirmed real DPS gain strictly above `NOISE_SIGMAS = 2.0`.
    pub top_real_gain_dps: f64,
    pub top_item_name: Option<String>,
    pub top_item_id: Option<u32>,
    /// Distinct `item_id in pools[d]` with confirmed `g_i > 0.0`.
    pub upgrade_count: usize,
    /// Distinct `item_id in pools[d]` with raw `delta > 0` and `real_gain == false`.
    pub noise_count: usize,
    /// Eligible dungeon loot pool denominator `N_pool(d)` (`0` in `TopGainFallback`).
    pub pool_size: usize,
    /// Eligible items in `pools[d]` absent from the simmed Droptimizer run (`WP-F5`).
    pub not_simmed_count: usize,
    pub status: GainNoiseStatus,
}

/// Ranked M+ dungeon EV plan derived from a selected Droptimizer run.
#[derive(Clone, Debug, PartialEq)]
pub struct MplusPlan {
    pub mode: MplusRankingMode,
    pub run_id: String,
    pub focus: Focus,
    pub drop_ilvl: Option<u32>,
    pub effective_spec: String,
    pub simmed_spec: Option<String>,
    pub spec_differs: bool,
    pub total_not_simmed: usize,
    pub dungeons: Vec<MplusDungeonRow>,
}

/// Top-level result of M+ dungeon EV evaluation, including explicit empty state (`WP-F5`).
#[derive(Clone, Debug, PartialEq)]
pub enum MplusPlanResult {
    NoDroptimizerRun,
    Ranked(MplusPlan),
}

fn parse_ilvl_from_droptimizer_comment(simc_text: &str) -> Option<u32> {
    for line in simc_text.lines() {
        let low = line.to_ascii_lowercase();
        if let Some(pos) = low.find("droptimizer")
            && let Some(ilvl_pos) = low[pos..].find("ilvl ")
        {
            let rest = &line[pos + ilvl_pos + 5..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(n) = digits.parse::<u32>()
                && n > 0
            {
                return Some(n);
            }
        }
    }
    None
}

/// Derives Droptimizer kind, drop ilvl, and simmed spec purely from in-memory meta entries,
/// `.simc` text, and `Report` (`DN4`). Returns `None` if the run is not a Droptimizer run.
pub fn derive_droptimizer_run_info_from_parts(
    run_id: &str,
    meta: Option<&[MetaEntry]>,
    simc_text: Option<&str>,
    report: &Report,
) -> Option<DroptimizerRunInfo> {
    let meta_drops: Vec<&MetaEntry> = meta
        .unwrap_or(&[])
        .iter()
        .filter(|m| m.kind.eq_ignore_ascii_case("drop"))
        .collect();
    let has_report_drops = report
        .rows
        .iter()
        .any(|r| r.origin == Origin::Drop && r.items.len() == 1);
    if meta_drops.is_empty() && !has_report_drops {
        return None;
    }

    // Prefer ilvl from `kind == "drop"` meta entries (most frequent, tie-broken by highest ilvl),
    // then Droptimizer comment header, then first Drop row's item ilevel.
    let drop_ilvl = {
        let mut counts: BTreeMap<u32, usize> = BTreeMap::new();
        for m in &meta_drops {
            if let Some(ilvl) = m.ilvl
                && ilvl > 0
            {
                *counts.entry(ilvl).or_insert(0) += 1;
            }
        }
        counts
            .into_iter()
            .max_by_key(|&(ilvl, count)| (count, ilvl))
            .map(|(ilvl, _)| ilvl)
            .or_else(|| simc_text.and_then(parse_ilvl_from_droptimizer_comment))
            .or_else(|| {
                report
                    .rows
                    .iter()
                    .filter(|r| r.origin == Origin::Drop)
                    .filter_map(|r| r.items.first().and_then(|i| i.ilevel))
                    .max()
            })
    };

    // Derive simmed loot spec from `.simc` (`# loot_spec=` > `spec=`) normalized via `wow::lookup_spec`,
    // falling back to `report.spec` via `wow::lookup_spec_by_display`.
    let simmed_spec = simc_text
        .and_then(|text| parse_simc_text(text).ok())
        .and_then(|p| {
            p.loot_spec.or_else(|| {
                wow::lookup_spec(&p.class_token, &p.spec).map(|s| s.spec_token.to_string())
            })
        })
        .or_else(|| wow::lookup_spec_by_display(&report.spec).map(|s| s.spec_token.to_string()));

    Some(DroptimizerRunInfo {
        run_id: run_id.to_string(),
        drop_ilvl,
        simmed_spec,
    })
}

/// Reads `run.meta` and the run's `.simc` file in `run.dir` to derive `DroptimizerRunInfo` (`DN4`).
pub fn derive_droptimizer_run_info(run: &Run, report: &Report) -> Option<DroptimizerRunInfo> {
    let meta = run.meta.as_deref().and_then(|p| read_meta(p).ok());
    let simc_path = run.dir.join(format!("{}.simc", run.id));
    let simc_text = fs::read_to_string(&simc_path).ok().or_else(|| {
        fs::read_dir(&run.dir)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("simc"))
            .find_map(|p| fs::read_to_string(p).ok())
    });
    derive_droptimizer_run_info_from_parts(&run.id, meta.as_deref(), simc_text.as_deref(), report)
}

fn run_focus_match_tier(report: &Report, focus: Focus) -> u8 {
    let has_mplus = rank::focus_tags(Focus::MPlus)
        .iter()
        .any(|t| report.baselines.contains_key(t));
    let has_raid = rank::focus_tags(Focus::Raid)
        .iter()
        .any(|t| report.baselines.contains_key(t));
    match focus {
        Focus::MPlus => u8::from(has_mplus) * 2,
        Focus::Raid => u8::from(has_raid) * 2,
        Focus::Both => {
            if has_mplus && has_raid {
                2
            } else if has_mplus || has_raid {
                1
            } else {
                0
            }
        }
    }
}

/// Selects the latest Droptimizer run matching `focus` from `(run, report, info)` candidates.
/// Returns the index of the best matching run, or `None` if no Droptimizer run exists.
pub fn select_latest_droptimizer_index<'a>(
    runs: &'a [(&'a Run, &'a Report, Option<DroptimizerRunInfo>)],
    focus: Focus,
) -> Option<usize> {
    runs.iter()
        .enumerate()
        .filter_map(|(idx, (run, report, info))| {
            info.as_ref()?;
            let tier = run_focus_match_tier(report, focus);
            (tier > 0).then_some((idx, tier, run.modified, &run.id))
        })
        .max_by(|a, b| {
            a.1.cmp(&b.1)
                .then_with(|| a.2.cmp(&b.2))
                .then_with(|| a.3.cmp(b.3))
        })
        .map(|(idx, _, _, _)| idx)
}

#[derive(Clone, Debug)]
struct CollapsedDropItem {
    item_id: u32,
    name: String,
    real_gain: f64,
    raw_dps: f64,
    within_noise: bool,
}

impl CollapsedDropItem {
    fn is_better_than(&self, other: &Self) -> bool {
        let rank_of = |x: &Self| -> u8 {
            if x.real_gain > 0.0 {
                2
            } else if x.within_noise {
                1
            } else {
                0
            }
        };
        let ra = rank_of(self);
        let rb = rank_of(other);
        if ra != rb {
            return ra > rb;
        }
        if ra == 2 {
            self.real_gain > other.real_gain
        } else {
            self.raw_dps > other.raw_dps
        }
    }
}

/// Ranks Mythic+ dungeons by expected DPS value per timed run (`EV_per_run`) with strict
/// `(dungeon_name, item_id)` deduplication, strict intersection of BOTH numerator `Σ(g_i)` and
/// `k(d)` with `item_id ∈ pools[d]` (guaranteeing `0.0 <= any_upgrade_chance <= 0.40`),
/// `NOISE_SIGMAS = 2.0` (`real_gain()`) filtering, loot-spec mismatch counting, and
/// `MplusRankingMode::TopGainFallback` when `pools` is absent or empty (`WP-F5`, `WP-F7`, `DN3`).
pub fn rank_mplus_dungeons(
    report: &Report,
    run_info: &DroptimizerRunInfo,
    focus: Focus,
    effective_spec: &str,
    pools: Option<&BTreeMap<String, BTreeSet<u32>>>,
) -> MplusPlan {
    let stages = rank::ranking_stages(&report.baselines, focus);

    // 1. Group Droptimizer M+ dungeon rows strictly by `(dungeon_name, item_id)` (never `title`).
    let mut by_dungeon_item: HashMap<(String, u32), CollapsedDropItem> = HashMap::new();
    let mut simmed_dungeons: BTreeSet<String> = BTreeSet::new();

    for row in &report.rows {
        if row.origin != Origin::Drop {
            continue;
        }
        let Some(info) = row.info.as_ref() else {
            continue;
        };
        if info.kind != SourceKind::Dungeon {
            continue;
        }
        let Some(dungeon) = info.instance.as_deref() else {
            continue;
        };
        if dungeon.is_empty() {
            continue;
        }
        let Some(item_id) = row
            .item_id
            .or_else(|| (row.items.len() == 1).then(|| row.items[0].id))
        else {
            continue;
        };
        let delta = rank::score_with_stages(&row.deltas, stages);
        let real_gain = real_gain_dps(delta);
        let raw_dps = delta
            .map(|d| if d.dps.is_finite() { d.dps } else { 0.0 })
            .unwrap_or(0.0);
        let within_noise = is_within_sim_noise(delta);
        let name = if !info.name.is_empty() {
            info.name.clone()
        } else {
            row.title.clone()
        };

        let cand = CollapsedDropItem {
            item_id,
            name,
            real_gain,
            raw_dps,
            within_noise,
        };
        simmed_dungeons.insert(dungeon.to_string());
        let key = (dungeon.to_string(), item_id);
        match by_dungeon_item.get_mut(&key) {
            Some(existing) => {
                if cand.is_better_than(existing) {
                    *existing = cand;
                }
            }
            None => {
                by_dungeon_item.insert(key, cand);
            }
        }
    }

    let eff_spec = effective_spec.trim().to_string();
    let spec_differs = run_info.simmed_spec.as_deref().is_some_and(|s| {
        !s.is_empty() && !eff_spec.is_empty() && !s.eq_ignore_ascii_case(&eff_spec)
    });

    let has_nonempty_pools =
        pools.is_some_and(|m| !m.is_empty() && m.values().any(|s| !s.is_empty()));

    let mut dungeons: Vec<MplusDungeonRow> = Vec::new();
    let mode = if has_nonempty_pools {
        let pool_map = pools.expect("checked has_nonempty_pools");
        for (dungeon, pool_ids) in pool_map {
            let n_pool = pool_ids.len();
            if n_pool == 0 {
                dungeons.push(MplusDungeonRow {
                    dungeon: dungeon.clone(),
                    ev_per_run: 0.0,
                    any_upgrade_chance: 0.0,
                    top_gain_dps: 0.0,
                    top_real_gain_dps: 0.0,
                    top_item_name: None,
                    top_item_id: None,
                    upgrade_count: 0,
                    noise_count: 0,
                    pool_size: 0,
                    not_simmed_count: 0,
                    status: GainNoiseStatus::NoUpgrade,
                });
                continue;
            }

            let mut sum_g = 0.0f64;
            let mut k = 0usize;
            let mut noise_count = 0usize;
            let mut not_simmed_count = 0usize;
            let mut best_real: Option<&CollapsedDropItem> = None;
            let mut best_noise: Option<&CollapsedDropItem> = None;

            // Strict intersection: ONLY item_id ∈ pools[d] enters Σ(g_i) and k(d).
            for &item_id in pool_ids {
                let Some(entry) = by_dungeon_item.get(&(dungeon.clone(), item_id)) else {
                    not_simmed_count += 1;
                    continue;
                };
                if entry.real_gain > 0.0 {
                    sum_g += entry.real_gain;
                    k += 1;
                    if best_real.is_none_or(|b| {
                        entry.real_gain > b.real_gain
                            || (entry.real_gain == b.real_gain && entry.item_id < b.item_id)
                    }) {
                        best_real = Some(entry);
                    }
                } else if entry.within_noise {
                    noise_count += 1;
                    if best_noise.is_none_or(|b| {
                        entry.raw_dps > b.raw_dps
                            || (entry.raw_dps == b.raw_dps && entry.item_id < b.item_id)
                    }) {
                        best_noise = Some(entry);
                    }
                }
            }

            let ev_per_run = 0.40 * sum_g / (n_pool as f64);
            let any_upgrade_chance = (0.40 * (k as f64) / (n_pool as f64)).clamp(0.0, 0.40);
            let (status, top_real_gain_dps, top_gain_dps, top_item_name, top_item_id) =
                if let Some(br) = best_real {
                    (
                        GainNoiseStatus::RealGain,
                        br.real_gain,
                        br.real_gain,
                        Some(br.name.clone()),
                        Some(br.item_id),
                    )
                } else if let Some(bn) = best_noise {
                    (
                        GainNoiseStatus::WithinSimNoise,
                        0.0,
                        bn.raw_dps,
                        Some(bn.name.clone()),
                        Some(bn.item_id),
                    )
                } else {
                    (GainNoiseStatus::NoUpgrade, 0.0, 0.0, None, None)
                };

            dungeons.push(MplusDungeonRow {
                dungeon: dungeon.clone(),
                ev_per_run,
                any_upgrade_chance,
                top_gain_dps,
                top_real_gain_dps,
                top_item_name,
                top_item_id,
                upgrade_count: k,
                noise_count,
                pool_size: n_pool,
                not_simmed_count,
                status,
            });
        }

        dungeons.sort_by(|a, b| {
            a.status
                .sort_rank()
                .cmp(&b.status.sort_rank())
                .then_with(|| b.ev_per_run.total_cmp(&a.ev_per_run))
                .then_with(|| b.top_real_gain_dps.total_cmp(&a.top_real_gain_dps))
                .then_with(|| b.top_gain_dps.total_cmp(&a.top_gain_dps))
                .then_with(|| a.dungeon.cmp(&b.dungeon))
        });
        MplusRankingMode::ExpectedValue
    } else {
        // Fallback when rb_equippable-items.json is uncached or all pools are empty:
        // rank by confirmed real Top Gain without dividing by zero.
        for dungeon in simmed_dungeons {
            let mut k = 0usize;
            let mut noise_count = 0usize;
            let mut best_real: Option<&CollapsedDropItem> = None;
            let mut best_noise: Option<&CollapsedDropItem> = None;

            for ((d, _), entry) in &by_dungeon_item {
                if d != &dungeon {
                    continue;
                }
                if entry.real_gain > 0.0 {
                    k += 1;
                    if best_real.is_none_or(|b| {
                        entry.real_gain > b.real_gain
                            || (entry.real_gain == b.real_gain && entry.item_id < b.item_id)
                    }) {
                        best_real = Some(entry);
                    }
                } else if entry.within_noise {
                    noise_count += 1;
                    if best_noise.is_none_or(|b| {
                        entry.raw_dps > b.raw_dps
                            || (entry.raw_dps == b.raw_dps && entry.item_id < b.item_id)
                    }) {
                        best_noise = Some(entry);
                    }
                }
            }

            let (status, top_real_gain_dps, top_gain_dps, top_item_name, top_item_id) =
                if let Some(br) = best_real {
                    (
                        GainNoiseStatus::RealGain,
                        br.real_gain,
                        br.real_gain,
                        Some(br.name.clone()),
                        Some(br.item_id),
                    )
                } else if let Some(bn) = best_noise {
                    (
                        GainNoiseStatus::WithinSimNoise,
                        0.0,
                        bn.raw_dps,
                        Some(bn.name.clone()),
                        Some(bn.item_id),
                    )
                } else {
                    (GainNoiseStatus::NoUpgrade, 0.0, 0.0, None, None)
                };

            dungeons.push(MplusDungeonRow {
                dungeon,
                ev_per_run: 0.0,
                any_upgrade_chance: 0.0,
                top_gain_dps,
                top_real_gain_dps,
                top_item_name,
                top_item_id,
                upgrade_count: k,
                noise_count,
                pool_size: 0,
                not_simmed_count: 0,
                status,
            });
        }

        dungeons.sort_by(|a, b| {
            a.status
                .sort_rank()
                .cmp(&b.status.sort_rank())
                .then_with(|| b.top_real_gain_dps.total_cmp(&a.top_real_gain_dps))
                .then_with(|| b.top_gain_dps.total_cmp(&a.top_gain_dps))
                .then_with(|| a.dungeon.cmp(&b.dungeon))
        });
        MplusRankingMode::TopGainFallback
    };

    let total_not_simmed = dungeons.iter().map(|d| d.not_simmed_count).sum();

    MplusPlan {
        mode,
        run_id: run_info.run_id.clone(),
        focus,
        drop_ilvl: run_info.drop_ilvl,
        effective_spec: eff_spec,
        simmed_spec: run_info.simmed_spec.clone(),
        spec_differs,
        total_not_simmed,
        dungeons,
    }
}

/// One `+1` rank upgrade step from an equipped item's current upgrade rank.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextUpgradeStep {
    pub next_bonus_id: u32,
    pub next_level: u32,
    pub next_full_name: String,
    pub next_ilvl: Option<u32>,
    pub currency_id: u32,
    pub currency_name: String,
    pub cost: u32,
}

/// Decoded upgrade-track metadata for an item's active season bonus ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecodedUpgrade {
    pub bonus_id: u32,
    pub group: u32,
    pub track_name: String,
    pub full_name: String,
    pub level: u32,
    pub max: u32,
    pub item_level: Option<u32>,
    pub next_step: Option<NextUpgradeStep>,
}

#[derive(Clone, Debug)]
struct RawBonusUpgrade {
    bonus_id: u32,
    group: u32,
    level: u32,
    max: u32,
    track_name: String,
    full_name: String,
    item_level: Option<u32>,
    currency_id: Option<u32>,
    currency_name: Option<String>,
    cost: Option<u32>,
}

/// Headless upgrade-track ladder built from Raidbots `rb_bonuses.json` for `max(upgrade.seasonId)`.
#[derive(Clone, Debug, Default)]
pub struct UpgradeCatalog {
    season_id: u32,
    by_bonus_id: BTreeMap<u32, RawBonusUpgrade>,
    by_group_level: BTreeMap<(u32, u32), u32>,
    track_max_ilvls: BTreeMap<String, u32>,
}

#[derive(Deserialize)]
struct BonusFileEntry {
    #[serde(default)]
    id: Option<u32>,
    #[serde(rename = "itemLevel", default)]
    item_level: Option<BonusItemLevel>,
    #[serde(default)]
    upgrade: Option<BonusUpgradeObj>,
}

#[derive(Deserialize)]
struct BonusItemLevel {
    #[serde(default)]
    amount: Option<u32>,
}

#[derive(Deserialize)]
struct BonusUpgradeObj {
    #[serde(rename = "seasonId", default)]
    season_id: Option<u32>,
    #[serde(default)]
    group: Option<u32>,
    #[serde(default)]
    level: Option<u32>,
    #[serde(default)]
    max: Option<u32>,
    #[serde(default)]
    name: Option<String>,
    #[serde(rename = "fullName", default)]
    full_name: Option<String>,
    #[serde(rename = "bonusId", default)]
    bonus_id: Option<u32>,
    #[serde(rename = "itemLevel", default)]
    item_level: Option<u32>,
    #[serde(default)]
    currency: Option<BonusCurrency>,
    #[serde(default)]
    costs: Vec<BonusCostGroup>,
}

#[derive(Deserialize)]
struct BonusCurrency {
    #[serde(default)]
    id: Option<u32>,
    #[serde(default)]
    amount: Option<u32>,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Deserialize)]
struct BonusCostGroup {
    #[serde(default)]
    amounts: Vec<BonusCostAmount>,
}

#[derive(Deserialize)]
struct BonusCostAmount {
    #[serde(rename = "currencyId", default)]
    currency_id: Option<u32>,
    #[serde(default)]
    amount: Option<u32>,
    #[serde(default)]
    name: Option<String>,
}

/// Validates that raw bytes are a JSON object (`{`) representing Raidbots `bonuses.json` and
/// containing at least one entry with an integer `upgrade.seasonId`. Returns the highest season ID.
pub fn validate_bonuses_json_bytes(bytes: &[u8]) -> Result<u32, String> {
    let first = bytes
        .iter()
        .position(|c| !c.is_ascii_whitespace())
        .map(|i| bytes[i])
        .unwrap_or(0);
    if first != b'{' {
        return Err("rb_bonuses.json is not a JSON object".into());
    }
    let map: BTreeMap<String, BonusFileEntry> = serde_json::from_slice(bytes)
        .map_err(|e| format!("invalid JSON in rb_bonuses.json: {e}"))?;
    let max_season = map
        .values()
        .filter_map(|e| e.upgrade.as_ref()?.season_id)
        .max();
    max_season.ok_or_else(|| "rb_bonuses.json contains no upgrade.seasonId entries".into())
}

impl UpgradeCatalog {
    /// Parses Raidbots `rb_bonuses.json` text and selects `max(upgrade.seasonId)`.
    pub fn from_json_str(text: &str) -> Result<Self, String> {
        let first = text
            .as_bytes()
            .iter()
            .position(|c| !c.is_ascii_whitespace())
            .map(|i| text.as_bytes()[i])
            .unwrap_or(0);
        if first != b'{' {
            return Err("rb_bonuses.json is not a JSON object".into());
        }
        let map: BTreeMap<String, BonusFileEntry> =
            serde_json::from_str(text).map_err(|e| format!("parse rb_bonuses.json: {e}"))?;
        let Some(season_id) = map
            .values()
            .filter_map(|e| e.upgrade.as_ref()?.season_id)
            .max()
        else {
            return Err("rb_bonuses.json contains no upgrade.seasonId entries".into());
        };

        let mut by_bonus_id: BTreeMap<u32, RawBonusUpgrade> = BTreeMap::new();
        let mut by_group_level: BTreeMap<(u32, u32), u32> = BTreeMap::new();
        let mut track_max_ilvls: BTreeMap<String, u32> = BTreeMap::new();

        for (key, entry) in map {
            let Some(upg) = entry.upgrade else {
                continue;
            };
            if upg.season_id != Some(season_id) {
                continue;
            }
            let Some(group) = upg.group else {
                continue;
            };
            let Some(level) = upg.level else {
                continue;
            };
            let Some(max) = upg.max else {
                continue;
            };
            let Some(bonus_id) = upg
                .bonus_id
                .or(entry.id)
                .or_else(|| key.parse::<u32>().ok())
            else {
                continue;
            };
            let track_name = upg.name.unwrap_or_default();
            let full_name = upg
                .full_name
                .unwrap_or_else(|| format!("{track_name} {level}/{max}"));
            let item_level = upg
                .item_level
                .or_else(|| entry.item_level.and_then(|il| il.amount));

            let (currency_id, currency_name, cost) = if let Some(cur) = upg.currency {
                (cur.id, cur.name, cur.amount)
            } else if let Some(amt) = upg.costs.first().and_then(|c| c.amounts.first()) {
                (amt.currency_id, amt.name.clone(), amt.amount)
            } else {
                (None, None, None)
            };

            if let Some(ilvl) = item_level
                && !track_name.is_empty()
            {
                let key_low = track_name.to_ascii_lowercase();
                let cur_max = track_max_ilvls.entry(key_low).or_insert(0);
                if ilvl > *cur_max {
                    *cur_max = ilvl;
                }
            }

            by_group_level.insert((group, level), bonus_id);
            by_bonus_id.insert(
                bonus_id,
                RawBonusUpgrade {
                    bonus_id,
                    group,
                    level,
                    max,
                    track_name,
                    full_name,
                    item_level,
                    currency_id,
                    currency_name,
                    cost,
                },
            );
        }

        if by_bonus_id.is_empty() {
            return Err(format!(
                "rb_bonuses.json season {season_id} has no decodable upgrade entries"
            ));
        }

        Ok(Self {
            season_id,
            by_bonus_id,
            by_group_level,
            track_max_ilvls,
        })
    }

    /// Loads `rb_bonuses.json` from a file path.
    pub fn load_from_path(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        Self::from_json_str(&text)
    }

    /// Active season ID selected by this catalog (`max(upgrade.seasonId)`).
    pub fn season_id(&self) -> u32 {
        self.season_id
    }

    /// Number of decoded active-season upgrade bonus entries.
    pub fn len(&self) -> usize {
        self.by_bonus_id.len()
    }

    /// Returns true if the catalog has no decoded upgrade entries.
    pub fn is_empty(&self) -> bool {
        self.by_bonus_id.is_empty()
    }

    /// Decodes an item's `bonus_ids` into its active-season upgrade track and optional `+1` rank
    /// step. Reads upgrade currency and cost from the target rank (`level + 1`), returns
    /// `next_step: None` at max rank (`level >= max`), and guards `cost == 0` (`WP-N8`).
    pub fn decode_item(&self, bonus_ids: &[u32]) -> Option<DecodedUpgrade> {
        let cur = bonus_ids
            .iter()
            .filter_map(|id| self.by_bonus_id.get(id))
            .max_by_key(|e| (e.item_level.unwrap_or(0), e.level, e.bonus_id))?;

        let next_step = if cur.level < cur.max {
            self.by_group_level
                .get(&(cur.group, cur.level + 1))
                .and_then(|next_id| self.by_bonus_id.get(next_id))
                .and_then(|next| {
                    let currency_id = next.currency_id?;
                    let cost = next.cost?;
                    if cost == 0 {
                        return None;
                    }
                    let currency_name = next
                        .currency_name
                        .clone()
                        .or_else(|| mistcrest_name(currency_id).map(str::to_string))
                        .unwrap_or_else(|| format!("Currency {currency_id}"));
                    Some(NextUpgradeStep {
                        next_bonus_id: next.bonus_id,
                        next_level: next.level,
                        next_full_name: next.full_name.clone(),
                        next_ilvl: next.item_level,
                        currency_id,
                        currency_name,
                        cost,
                    })
                })
        } else {
            None
        };

        Some(DecodedUpgrade {
            bonus_id: cur.bonus_id,
            group: cur.group,
            track_name: cur.track_name.clone(),
            full_name: cur.full_name.clone(),
            level: cur.level,
            max: cur.max,
            item_level: cur.item_level,
            next_step,
        })
    }

    /// Returns the maximum item level for a track name (case-insensitive, e.g. `"Hero"` -> `321`).
    pub fn track_max_ilvl(&self, track_name: &str) -> Option<u32> {
        self.track_max_ilvls
            .get(&track_name.trim().to_ascii_lowercase())
            .copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) const SYNTHETIC_BONUSES_JSON: &str = r#"{
        "9999": {
            "id": 9999,
            "upgrade": {
                "group": 500,
                "level": 1,
                "max": 6,
                "name": "OldHero",
                "fullName": "OldHero 1/6",
                "bonusId": 9999,
                "itemLevel": 610,
                "seasonId": 30
            }
        },
        "12817": {
            "id": 12817,
            "itemLevel": { "amount": 266 },
            "upgrade": {
                "group": 614,
                "level": 1,
                "max": 6,
                "name": "Adventurer",
                "fullName": "Adventurer 1/6",
                "bonusId": 12817,
                "itemLevel": 266,
                "seasonId": 37
            }
        },
        "12818": {
            "id": 12818,
            "itemLevel": { "amount": 269 },
            "upgrade": {
                "group": 614,
                "level": 2,
                "max": 6,
                "name": "Adventurer",
                "fullName": "Adventurer 2/6",
                "bonusId": 12818,
                "itemLevel": 269,
                "seasonId": 37,
                "currency": { "id": 3442, "amount": 20, "name": "Adventurer Mistcrest" }
            }
        },
        "12825": {
            "id": 12825,
            "upgrade": {
                "group": 615,
                "level": 1,
                "max": 6,
                "name": "Veteran",
                "fullName": "Veteran 1/6",
                "bonusId": 12825,
                "itemLevel": 279,
                "seasonId": 37
            }
        },
        "12830": {
            "id": 12830,
            "upgrade": {
                "group": 615,
                "level": 6,
                "max": 6,
                "name": "Veteran",
                "fullName": "Veteran 6/6",
                "bonusId": 12830,
                "itemLevel": 295,
                "seasonId": 37,
                "currency": { "id": 3443, "amount": 20, "name": "Veteran Mistcrest" }
            }
        },
        "12838": {
            "id": 12838,
            "upgrade": {
                "group": 616,
                "level": 6,
                "max": 6,
                "name": "Champion",
                "fullName": "Champion 6/6",
                "bonusId": 12838,
                "itemLevel": 308,
                "seasonId": 37,
                "currency": { "id": 3444, "amount": 20, "name": "Champion Mistcrest" }
            }
        },
        "12841": {
            "id": 12841,
            "upgrade": {
                "group": 617,
                "level": 1,
                "max": 6,
                "name": "Hero",
                "fullName": "Hero 1/6",
                "bonusId": 12841,
                "itemLevel": 305,
                "seasonId": 37
            }
        },
        "12842": {
            "id": 12842,
            "upgrade": {
                "group": 617,
                "level": 2,
                "max": 6,
                "name": "Hero",
                "fullName": "Hero 2/6",
                "bonusId": 12842,
                "itemLevel": 308,
                "seasonId": 37,
                "costs": [
                    {
                        "amounts": [
                            { "currencyId": 3445, "amount": 20, "name": "Hero Mistcrest" }
                        ]
                    }
                ]
            }
        },
        "12846": {
            "id": 12846,
            "upgrade": {
                "group": 617,
                "level": 6,
                "max": 6,
                "name": "Hero",
                "fullName": "Hero 6/6",
                "bonusId": 12846,
                "itemLevel": 321,
                "seasonId": 37,
                "currency": { "id": 3445, "amount": 20, "name": "Hero Mistcrest" }
            }
        },
        "12849": {
            "id": 12849,
            "upgrade": {
                "group": 618,
                "level": 1,
                "max": 6,
                "name": "Myth",
                "fullName": "Myth 1/6",
                "bonusId": 12849,
                "itemLevel": 318,
                "seasonId": 37
            }
        },
        "12850": {
            "id": 12850,
            "upgrade": {
                "group": 618,
                "level": 2,
                "max": 6,
                "name": "Myth",
                "fullName": "Myth 2/6",
                "bonusId": 12850,
                "itemLevel": 321,
                "seasonId": 37,
                "currency": { "id": 3446, "amount": 20, "name": "Myth Mistcrest" }
            }
        },
        "12854": {
            "id": 12854,
            "upgrade": {
                "group": 618,
                "level": 6,
                "max": 6,
                "name": "Myth",
                "fullName": "Myth 6/6",
                "bonusId": 12854,
                "itemLevel": 334,
                "seasonId": 37,
                "currency": { "id": 3446, "amount": 20, "name": "Myth Mistcrest" }
            }
        }
    }"#;

    #[test]
    fn upgrade_catalog_selects_max_season_reads_target_rank_cost_and_stops_at_max() {
        let cat = UpgradeCatalog::from_json_str(SYNTHETIC_BONUSES_JSON).unwrap();
        assert_eq!(cat.season_id(), 37);
        // Old seasonId 30 bonus ID must be ignored.
        assert!(cat.decode_item(&[9999]).is_none());

        // Rank 1 omits currency/costs; next_step reads currency/cost from Rank 2.
        let adv1 = cat.decode_item(&[6652, 12817]).unwrap();
        assert_eq!(adv1.track_name, "Adventurer");
        assert_eq!(adv1.level, 1);
        assert_eq!(adv1.max, 6);
        assert_eq!(adv1.item_level, Some(266));
        let step = adv1.next_step.unwrap();
        assert_eq!(step.next_bonus_id, 12818);
        assert_eq!(step.next_level, 2);
        assert_eq!(step.next_ilvl, Some(269));
        assert_eq!(step.currency_id, CURRENCY_ADVENTURER_MISTCREST);
        assert_eq!(step.currency_name, "Adventurer Mistcrest");
        assert_eq!(step.cost, 20);

        // Falls back to costs[0].amounts[0] when `currency` object is absent (Hero 1 -> 2).
        let hero1 = cat.decode_item(&[12841]).unwrap();
        let hero_step = hero1.next_step.unwrap();
        assert_eq!(hero_step.next_bonus_id, 12842);
        assert_eq!(hero_step.currency_id, CURRENCY_HERO_MISTCREST);
        assert_eq!(hero_step.cost, 20);

        // Rank 6/6 returns next_step: None.
        let myth6 = cat.decode_item(&[12854]).unwrap();
        assert_eq!(myth6.level, 6);
        assert_eq!(myth6.max, 6);
        assert!(myth6.next_step.is_none());

        // Track max ilvls match seasonId 37 caps (295 / 308 / 321 / 334).
        assert_eq!(cat.track_max_ilvl("Veteran"), Some(295));
        assert_eq!(cat.track_max_ilvl("Champion"), Some(308));
        assert_eq!(cat.track_max_ilvl("Hero"), Some(321));
        assert_eq!(cat.track_max_ilvl("Myth"), Some(334));
        assert_eq!(cat.track_max_ilvl("hero"), Some(321));
    }

    #[test]
    fn upgrade_catalog_guards_zero_cost_against_divide_by_zero() {
        let zero_cost_json = r#"{
            "12841": {
                "id": 12841,
                "upgrade": {
                    "group": 617,
                    "level": 1,
                    "max": 6,
                    "name": "Hero",
                    "fullName": "Hero 1/6",
                    "bonusId": 12841,
                    "itemLevel": 305,
                    "seasonId": 37
                }
            },
            "12842": {
                "id": 12842,
                "upgrade": {
                    "group": 617,
                    "level": 2,
                    "max": 6,
                    "name": "Hero",
                    "fullName": "Hero 2/6",
                    "bonusId": 12842,
                    "itemLevel": 308,
                    "seasonId": 37,
                    "currency": { "id": 3445, "amount": 0, "name": "Hero Mistcrest" }
                }
            }
        }"#;
        let cat = UpgradeCatalog::from_json_str(zero_cost_json).unwrap();
        let decoded = cat.decode_item(&[12841]).unwrap();
        assert!(
            decoded.next_step.is_none(),
            "cost == 0 target rank must fail closed to next_step: None"
        );
        assert_eq!(real_dps_per_20(500.0, 0), 0.0);
        assert_eq!(real_dps_per_20(-10.0, 20), 0.0);
        assert_eq!(real_dps_per_20(0.0, 20), 0.0);
        assert!((real_dps_per_20(420.0, 20) - 420.0).abs() < 1e-9);
        assert!((real_dps_per_20(420.0, 10) - 840.0).abs() < 1e-9);
    }

    #[test]
    fn mistcrest_balances_parses_simc_upgrade_currencies_and_ignores_unknown_ids() {
        let raw = "c:1792:13373/c:3442:112/c:3445:368/c:3443:171/c:3444:121/c:3446:61/i:274476:7";
        let bal = MistcrestBalances::parse_upgrade_currencies(raw).unwrap();
        assert_eq!(bal.adventurer, 112);
        assert_eq!(bal.veteran, 171);
        assert_eq!(bal.champion, 121);
        assert_eq!(bal.hero, 368);
        assert_eq!(bal.myth, 61);
        assert_eq!(bal.get(CURRENCY_HERO_MISTCREST), Some(368));
        assert_eq!(bal.get(1792), None);

        // Unrelated currencies only -> None
        assert!(MistcrestBalances::parse_upgrade_currencies("c:1792:500/i:274476:7").is_none());
        // Explicit zero balance still counts as parsed
        let zeros = MistcrestBalances::parse_upgrade_currencies("c:3442:0").unwrap();
        assert_eq!(zeros, MistcrestBalances::default());
    }

    #[test]
    fn validate_bonuses_json_bytes_accepts_object_and_rejects_array_or_missing_season() {
        assert_eq!(
            validate_bonuses_json_bytes(SYNTHETIC_BONUSES_JSON.as_bytes()).unwrap(),
            37
        );
        assert!(validate_bonuses_json_bytes(b"[{\"id\":1}]").is_err());
        assert!(validate_bonuses_json_bytes(b"{\"1\":{\"id\":1}}").is_err());
        assert!(validate_bonuses_json_bytes(b"{broken").is_err());
    }

    fn synthetic_drop_row(
        ps_name: &str,
        title: &str,
        dungeon: &str,
        item_id: u32,
        slot: &str,
        tag: crate::simc_json::Tag,
        delta: Delta,
    ) -> crate::rank::Row {
        let mut deltas = BTreeMap::new();
        deltas.insert(tag, delta);
        crate::rank::Row {
            name: ps_name.to_string(),
            title: title.to_string(),
            subtitle: format!("{dungeon} / Boss"),
            slot: Some(slot.to_string()),
            items: vec![crate::simc_input::ItemSpec {
                slot: slot.to_string(),
                id: item_id,
                ilevel: Some(334),
                ..Default::default()
            }],
            info: Some(crate::items::ItemInfo {
                name: title.to_string(),
                kind: SourceKind::Dungeon,
                instance: Some(dungeon.to_string()),
                boss: Some("Boss".to_string()),
            }),
            origin: Origin::Drop,
            talents: None,
            deltas,
            score: Some(delta),
            mapped: true,
            replaces: None,
            item_id: Some(item_id),
        }
    }

    fn synthetic_mplus_report(rows: Vec<crate::rank::Row>) -> Report {
        let mut baselines = BTreeMap::new();
        baselines.insert(
            crate::simc_json::Tag::Route,
            crate::rank::Baseline {
                mean: 100_000.0,
                err: 100.0,
            },
        );
        Report {
            run_id: "20261226_droptimizer".into(),
            kind: crate::rank::RunKind::Gear,
            player: "Nemreaper".into(),
            spec: "Subtlety Rogue".into(),
            talents: String::new(),
            ilevel: 325.0,
            baselines,
            scale_factors: BTreeMap::new(),
            equipped: Vec::new(),
            rows,
            focus: Focus::MPlus,
            stage_errors: Vec::new(),
        }
    }

    #[test]
    fn rank_mplus_dungeons_dedups_by_item_id_keeps_same_title_distinct_and_filters_noise() {
        use crate::simc_json::Tag;

        // Dual-slot ring (id=1001) appears in finger1 (+1000 real) AND finger2 (+600 real):
        // must collapse to ONE item with best gain +1000.
        // Two distinct items (id=1002, id=1003) share the exact same title "Shared Name":
        // must remain TWO distinct items in EV and k(d).
        // Dungeon B has only a within-sim-noise item (+500 dps, pct=0.5, err=0.4 -> 0.5 < 2*0.4):
        // must be labeled WithinSimNoise and sorted AFTER Dungeon A (RealGain).
        let rows = vec![
            synthetic_drop_row(
                "drop_f1_1001",
                "Ring of Power",
                "Temple of Sethraliss",
                1001,
                "finger1",
                Tag::Route,
                Delta {
                    pct: 1.0,
                    err: 0.2,
                    dps: 1000.0,
                },
            ),
            synthetic_drop_row(
                "drop_f2_1001",
                "Ring of Power",
                "Temple of Sethraliss",
                1001,
                "finger2",
                Tag::Route,
                Delta {
                    pct: 0.6,
                    err: 0.2,
                    dps: 600.0,
                },
            ),
            synthetic_drop_row(
                "drop_head_1002",
                "Shared Name",
                "Temple of Sethraliss",
                1002,
                "head",
                Tag::Route,
                Delta {
                    pct: 0.8,
                    err: 0.2,
                    dps: 800.0,
                },
            ),
            synthetic_drop_row(
                "drop_chest_1003",
                "Shared Name",
                "Temple of Sethraliss",
                1003,
                "chest",
                Tag::Route,
                Delta {
                    pct: 0.6,
                    err: 0.2,
                    dps: 600.0,
                },
            ),
            // Noise-only dungeon (raw delta > 0, but pct 0.5 < 2.0 * 0.4)
            synthetic_drop_row(
                "drop_trinket_2001",
                "Noisy Charm",
                "Murder Row",
                2001,
                "trinket1",
                Tag::Route,
                Delta {
                    pct: 0.5,
                    err: 0.4,
                    dps: 500.0,
                },
            ),
        ];
        let report = synthetic_mplus_report(rows);
        let run_info = DroptimizerRunInfo {
            run_id: report.run_id.clone(),
            drop_ilvl: Some(334),
            simmed_spec: Some("subtlety".into()),
        };

        let mut pools = BTreeMap::new();
        pools.insert(
            "Temple of Sethraliss".into(),
            BTreeSet::from([1001, 1002, 1003, 1004]),
        );
        pools.insert("Murder Row".into(), BTreeSet::from([2001, 2002]));

        let plan = rank_mplus_dungeons(&report, &run_info, Focus::MPlus, "subtlety", Some(&pools));
        assert_eq!(plan.mode, MplusRankingMode::ExpectedValue);
        assert!(!plan.spec_differs);
        assert_eq!(plan.dungeons.len(), 2);

        // Temple: sum_g = 1000 + 800 + 600 = 2400, N_pool = 4 -> EV = 0.40 * 2400 / 4 = 240.0
        // k = 3 -> any_upgrade_chance = 0.40 * 3 / 4 = 0.30
        let temple = &plan.dungeons[0];
        assert_eq!(temple.dungeon, "Temple of Sethraliss");
        assert_eq!(temple.status, GainNoiseStatus::RealGain);
        assert_eq!(temple.upgrade_count, 3);
        assert_eq!(temple.pool_size, 4);
        assert_eq!(temple.not_simmed_count, 1);
        assert!((temple.ev_per_run - 240.0).abs() < 1e-9);
        assert!((temple.any_upgrade_chance - 0.30).abs() < 1e-9);

        // Murder Row: noise only -> EV = 0, k = 0, noise_count = 1, sorted AFTER Temple
        let row = &plan.dungeons[1];
        assert_eq!(row.dungeon, "Murder Row");
        assert_eq!(row.status, GainNoiseStatus::WithinSimNoise);
        assert_eq!(row.status.label(), "Within sim noise");
        assert_eq!(row.ev_per_run, 0.0);
        assert_eq!(row.any_upgrade_chance, 0.0);
        assert_eq!(row.upgrade_count, 0);
        assert_eq!(row.noise_count, 1);
        assert!((row.top_gain_dps - 500.0).abs() < 1e-9);
    }

    #[test]
    fn rank_mplus_dungeons_intersects_with_loot_spec_pool_caps_chance_at_040_and_reports_not_simmed()
     {
        use crate::simc_json::Tag;

        // Older Subtlety Droptimizer run simmed 3 Subtlety items in Murder Row (3001, 3002, 3003).
        // User switches loot spec override to Outlaw whose Murder Row pool is only {3001, 3099}
        // (N_pool = 2; 3002 & 3003 are NOT in Outlaw's pool; 3099 was NOT simmed).
        // Without intersection, k would be 3 > N_pool=2 and any_upgrade_chance would be 0.60 > 0.40!
        // With strict intersection, ONLY 3001 counts -> k = 1, any_upgrade_chance = 0.20 <= 0.40,
        // and not_simmed_count = 1 (item 3099).
        let rows = vec![
            synthetic_drop_row(
                "drop_ring_3001",
                "Shared Ring",
                "Murder Row",
                3001,
                "finger1",
                Tag::Route,
                Delta {
                    pct: 1.0,
                    err: 0.1,
                    dps: 1000.0,
                },
            ),
            synthetic_drop_row(
                "drop_dagger_3002",
                "Sub Dagger 1",
                "Murder Row",
                3002,
                "main_hand",
                Tag::Route,
                Delta {
                    pct: 2.0,
                    err: 0.1,
                    dps: 2000.0,
                },
            ),
            synthetic_drop_row(
                "drop_trinket_3003",
                "Sub Trinket",
                "Murder Row",
                3003,
                "trinket1",
                Tag::Route,
                Delta {
                    pct: 1.5,
                    err: 0.1,
                    dps: 1500.0,
                },
            ),
        ];
        let report = synthetic_mplus_report(rows);
        let run_info = DroptimizerRunInfo {
            run_id: report.run_id.clone(),
            drop_ilvl: Some(321),
            simmed_spec: Some("subtlety".into()),
        };

        let mut outlaw_pools = BTreeMap::new();
        outlaw_pools.insert("Murder Row".into(), BTreeSet::from([3001, 3099]));

        let plan = rank_mplus_dungeons(
            &report,
            &run_info,
            Focus::MPlus,
            "outlaw",
            Some(&outlaw_pools),
        );
        assert!(plan.spec_differs);
        assert_eq!(plan.total_not_simmed, 1);
        let row = &plan.dungeons[0];
        assert_eq!(row.upgrade_count, 1);
        assert_eq!(row.pool_size, 2);
        assert_eq!(row.not_simmed_count, 1);
        assert!((row.ev_per_run - 200.0).abs() < 1e-9);
        assert!((row.any_upgrade_chance - 0.20).abs() < 1e-9);
        assert!(row.any_upgrade_chance <= 0.40);
    }

    #[test]
    fn rank_mplus_dungeons_empty_or_missing_pool_returns_top_gain_fallback_and_derives_meta() {
        use crate::simc_json::Tag;

        let rows = vec![synthetic_drop_row(
            "drop_ring_4001",
            "Fallback Ring",
            "Voidscar Arena",
            4001,
            "finger1",
            Tag::Route,
            Delta {
                pct: 1.2,
                err: 0.1,
                dps: 1200.0,
            },
        )];
        let report = synthetic_mplus_report(rows);
        let meta = vec![MetaEntry {
            name: "drop_ring_4001".into(),
            slot: "finger1".into(),
            kind: "drop".into(),
            id: 4001,
            item: "Fallback Ring".into(),
            source: "M+".into(),
            boss: "Voidscar Arena / Boss".into(),
            stats: String::new(),
            owned: false,
            ilvl: Some(321),
        }];
        let simc_txt = "rogue=\"Nemreaper\"\nlevel=90\nspec=subtlety\n# loot_spec=outlaw\nhead=,id=10,ilevel=321\n";
        let info = derive_droptimizer_run_info_from_parts(
            "20261226_droptimizer",
            Some(&meta),
            Some(simc_txt),
            &report,
        )
        .expect("droptimizer run detected");
        assert_eq!(info.drop_ilvl, Some(321));
        assert_eq!(info.simmed_spec.as_deref(), Some("outlaw"));

        // 1. Uncached catalog (None) -> TopGainFallback, no divide-by-zero
        let fallback_none = rank_mplus_dungeons(&report, &info, Focus::MPlus, "outlaw", None);
        assert_eq!(fallback_none.mode, MplusRankingMode::TopGainFallback);
        assert_eq!(fallback_none.dungeons.len(), 1);
        assert_eq!(fallback_none.dungeons[0].ev_per_run, 0.0);
        assert_eq!(fallback_none.dungeons[0].any_upgrade_chance, 0.0);
        assert!((fallback_none.dungeons[0].top_real_gain_dps - 1200.0).abs() < 1e-9);

        // 2. Empty pool map (N_pool == 0) -> TopGainFallback, no divide-by-zero
        let mut empty_pools = BTreeMap::new();
        empty_pools.insert("Voidscar Arena".into(), BTreeSet::new());
        let fallback_empty =
            rank_mplus_dungeons(&report, &info, Focus::MPlus, "outlaw", Some(&empty_pools));
        assert_eq!(fallback_empty.mode, MplusRankingMode::TopGainFallback);
        assert_eq!(fallback_empty.dungeons[0].pool_size, 0);
    }

    #[test]
    fn dn1_wp_f6_vault_verdict_suppresses_take_tokens_when_empty_or_skipped_and_fires_on_noise_only()
     {
        // 1. 0 Vault choices -> NoChoices (NEVER TakeTokens!)
        let empty = WeeklyPlanSimResult {
            version: WEEKLY_PLAN_RESULT_VERSION,
            kind: WeeklyPlanSimKind::Vault,
            char_key: "rogue/subtlety_nemreaper".into(),
            generated_at_ymd: "2026-12-26".into(),
            focus: "m+".into(),
            input_fingerprint: "v1:0000000000000001".into(),
            simc_version: None,
            loot_spec: None,
            skipped_choices: Vec::new(),
            entries: Vec::new(),
        };
        assert_eq!(evaluate_vault_result(&empty).0, VaultVerdict::NoChoices);

        // 2. Skipped choice present + no real gain -> InconclusiveWithSkipped (NEVER TakeTokens!)
        let with_skipped = WeeklyPlanSimResult {
            skipped_choices: vec![SkippedVaultChoice {
                name: "Vault Off-Hand".into(),
                slot: "off_hand".into(),
                item_id: 2001,
                reason: "Cannot equip with 2H".into(),
            }],
            entries: vec![WeeklyPlanEntry {
                label: "Noisy Ring".into(),
                slot: "finger1".into(),
                item_id: 2002,
                delta_dps: 120.0,
                sigma: 0.4,
                real_gain: 0.0,
                cost: 0,
                currency_id: 0,
                allocation: None,
            }],
            ..empty.clone()
        };
        assert_eq!(
            evaluate_vault_result(&with_skipped).0,
            VaultVerdict::InconclusiveWithSkipped
        );

        // 3. Zero skipped + all entries within noise or downgrade -> TakeTokens!
        let all_noise = WeeklyPlanSimResult {
            skipped_choices: Vec::new(),
            entries: vec![
                WeeklyPlanEntry {
                    label: "Downgrade Chest".into(),
                    slot: "chest".into(),
                    item_id: 2003,
                    delta_dps: -250.0,
                    sigma: 0.1,
                    real_gain: 0.0,
                    cost: 0,
                    currency_id: 0,
                    allocation: None,
                },
                WeeklyPlanEntry {
                    label: "Noisy Ring".into(),
                    slot: "finger1".into(),
                    item_id: 2002,
                    delta_dps: 120.0,
                    sigma: 0.4,
                    real_gain: 0.0,
                    cost: 0,
                    currency_id: 0,
                    allocation: None,
                },
            ],
            ..empty.clone()
        };
        let (verdict, sorted) = evaluate_vault_result(&all_noise);
        assert_eq!(verdict, VaultVerdict::TakeTokens);
        // Within-noise sorts before downgrade
        assert_eq!(sorted[0].item_id, 2002);
        assert_eq!(sorted[1].item_id, 2003);

        // 4. Real gain winner beats noise even if noise had a larger raw delta!
        let winner_res = WeeklyPlanSimResult {
            entries: vec![
                WeeklyPlanEntry {
                    label: "Huge Noisy Trinket".into(),
                    slot: "trinket1".into(),
                    item_id: 2004,
                    delta_dps: 900.0,
                    sigma: 1.5,
                    real_gain: 0.0,
                    cost: 0,
                    currency_id: 0,
                    allocation: None,
                },
                WeeklyPlanEntry {
                    label: "Real Gain Helm".into(),
                    slot: "head".into(),
                    item_id: 2005,
                    delta_dps: 600.0,
                    sigma: 0.1,
                    real_gain: 600.0,
                    cost: 0,
                    currency_id: 0,
                    allocation: None,
                },
            ],
            ..empty
        };
        let (v, s) = evaluate_vault_result(&winner_res);
        assert!(matches!(v, VaultVerdict::Winner { ref entry, .. } if entry.item_id == 2005));
        assert_eq!(s[0].item_id, 2005);
        assert_eq!(s[1].item_id, 2004);
    }

    #[test]
    fn wp_f7_wp_n8_crest_allocation_never_spends_on_noise_or_downgrades_and_tracks_remainder() {
        let entries = vec![
            WeeklyPlanEntry {
                label: "Chest: Hero 1/6 -> Hero 2/6".into(),
                slot: "chest".into(),
                item_id: 3001,
                delta_dps: 400.0,
                sigma: 0.1,
                real_gain: 400.0,
                cost: 20,
                currency_id: CURRENCY_HERO_MISTCREST,
                allocation: None,
            },
            WeeklyPlanEntry {
                label: "Head: Hero 2/6 -> Hero 3/6".into(),
                slot: "head".into(),
                item_id: 3002,
                delta_dps: 700.0,
                sigma: 0.1,
                real_gain: 700.0,
                cost: 20,
                currency_id: CURRENCY_HERO_MISTCREST,
                allocation: None,
            },
            WeeklyPlanEntry {
                label: "Ring: Hero 1/6 -> Hero 2/6".into(),
                slot: "finger1".into(),
                item_id: 3003,
                delta_dps: 500.0,
                sigma: 0.9,
                real_gain: 0.0, // within sim noise!
                cost: 20,
                currency_id: CURRENCY_HERO_MISTCREST,
                allocation: None,
            },
            WeeklyPlanEntry {
                label: "Back: Hero 1/6 -> Hero 2/6".into(),
                slot: "back".into(),
                item_id: 3004,
                delta_dps: -150.0,
                sigma: 0.1,
                real_gain: 0.0,
                cost: 20,
                currency_id: CURRENCY_HERO_MISTCREST,
                allocation: None,
            },
            WeeklyPlanEntry {
                label: "Zero Cost Bug Guard".into(),
                slot: "wrist".into(),
                item_id: 3005,
                delta_dps: 999.0,
                sigma: 0.05,
                real_gain: 999.0,
                cost: 0,
                currency_id: CURRENCY_HERO_MISTCREST,
                allocation: None,
            },
        ];

        // 25 Hero Mistcrests: enough for Head (20), leaving 5 unallocated -> Chest needs 15 more.
        let bal = MistcrestBalances {
            hero: 25,
            ..Default::default()
        };
        let plan = allocate_crest_upgrades(&entries, bal);
        assert_eq!(plan.rows[0].entry.item_id, 3002);
        assert_eq!(plan.rows[0].status, CrestAllocationStatus::AffordableNow);
        assert_eq!(plan.rows[1].entry.item_id, 3001);
        assert_eq!(
            plan.rows[1].status,
            CrestAllocationStatus::SaveNext { short_by: 15 }
        );
        // Remaining 5 Hero Mistcrests MUST NOT be spent on noise/downgrade/cost==0!
        assert_eq!(plan.remaining_balances.hero, 5);
        // Within-noise sorts AFTER confirmed real gains and before downgrades
        assert_eq!(plan.rows[2].status, CrestAllocationStatus::WithinSimNoise);
        assert_eq!(plan.rows[4].entry.item_id, 3004);
        assert_eq!(plan.rows[4].status, CrestAllocationStatus::NoUpgrade);

        // Manual Default on WeeklyPlanStore returns version == 1 (WP-N2).
        let def = WeeklyPlanStore::default();
        assert_eq!(def.version, 1);
        assert!(def.characters.is_empty());
    }

    #[test]
    fn f2_input_fingerprints_detect_focus_vault_equipped_bonus_and_legacy_empty_staleness() {
        let base_simc = r#"
rogue="Nemreaper"
level=90
spec=subtlety
head=,id=101,bonus_id=12841,ilevel=305

### Weekly Reward Choices
# Vault Ring A (334)
# finger1=,id=251020,bonus_id=12854
### End of Weekly Reward Choices
"#;
        let upgraded_simc = r#"
rogue="Nemreaper"
level=90
spec=subtlety
head=,id=101,bonus_id=12842,ilevel=308

### Weekly Reward Choices
# Vault Ring A (334)
# finger1=,id=251020,bonus_id=12854
### End of Weekly Reward Choices
"#;
        let other_vault_simc = r#"
rogue="Nemreaper"
level=90
spec=subtlety
head=,id=101,bonus_id=12841,ilevel=305

### Weekly Reward Choices
# Vault Ring B (334)
# finger1=,id=251099,bonus_id=12854
### End of Weekly Reward Choices
"#;
        let p_base = parse_simc_text(base_simc).unwrap();
        let p_upg = parse_simc_text(upgraded_simc).unwrap();
        let p_v2 = parse_simc_text(other_vault_simc).unwrap();

        let v_fp_mplus = vault_input_fingerprint(&p_base, &p_base.vault_items, Focus::MPlus);
        let v_fp_raid = vault_input_fingerprint(&p_base, &p_base.vault_items, Focus::Raid);
        let v_fp_other = vault_input_fingerprint(&p_v2, &p_v2.vault_items, Focus::MPlus);
        assert_ne!(v_fp_mplus, v_fp_raid);
        assert_ne!(v_fp_mplus, v_fp_other);
        assert_eq!(
            v_fp_mplus,
            vault_input_fingerprint(&p_base, &p_base.vault_items, Focus::MPlus)
        );

        let c_fp_base = crest_input_fingerprint(&p_base, Focus::MPlus);
        let c_fp_upg = crest_input_fingerprint(&p_upg, Focus::MPlus);
        let c_fp_raid = crest_input_fingerprint(&p_base, Focus::Raid);
        assert_ne!(c_fp_base, c_fp_upg);
        assert_ne!(c_fp_base, c_fp_raid);

        let mut res = WeeklyPlanSimResult {
            version: WEEKLY_PLAN_RESULT_VERSION,
            kind: WeeklyPlanSimKind::Vault,
            char_key: "rogue/subtlety_nemreaper".into(),
            generated_at_ymd: "2026-12-26".into(),
            focus: "m+".into(),
            input_fingerprint: v_fp_mplus.clone(),
            simc_version: None,
            loot_spec: None,
            skipped_choices: Vec::new(),
            entries: Vec::new(),
        };
        assert!(result_matches_fingerprint(&res, &v_fp_mplus));
        assert!(!result_matches_fingerprint(&res, &v_fp_raid));
        assert!(!result_matches_fingerprint(&res, &v_fp_other));

        // Legacy saved result without input_fingerprint must deserialize cleanly and be treated as stale.
        res.input_fingerprint.clear();
        assert!(!result_matches_fingerprint(&res, &v_fp_mplus));
        assert!(!result_matches_fingerprint(&res, ""));
    }
}
