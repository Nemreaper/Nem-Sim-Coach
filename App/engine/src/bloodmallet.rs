//! R11 — Bloodmallet Public SimC JSON Endpoints (`https://bloodmallet.com/chart/get/...`).
//!
//! Pure headless schema types, strict `"status" == "error"` guard (even on HTTP 200 OK),
//! polymorphic `sorted_data_keys` parsing (`Vec<String>` for `trinkets`/`races` vs
//! `BTreeMap<String, Vec<String>>` for `secondary_distributions`), mandatory `>= 12h` cache TTL
//! policy enforcement, and typed recommendation helpers. Zero UI and zero network access.
use crate::wow::WowSpec;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

pub const BLOODMALLET_BASE_URL: &str = "https://bloodmallet.com/chart/get";

/// Mandatory minimum local disk cache TTL for Bloodmallet responses (`12 hours = 43,200 seconds`).
pub const BLOODMALLET_MIN_CACHE_TTL_SECS: u64 = 12 * 3600;
/// Default local disk cache TTL for Bloodmallet responses (`12 hours`).
pub const BLOODMALLET_DEFAULT_CACHE_TTL_SECS: u64 = BLOODMALLET_MIN_CACHE_TTL_SECS;

/// Supported Bloodmallet public chart endpoints.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BloodmalletChartKind {
    Trinkets,
    Races,
    SecondaryDistributions,
}

impl BloodmalletChartKind {
    pub const ALL: [BloodmalletChartKind; 3] = [
        BloodmalletChartKind::Trinkets,
        BloodmalletChartKind::Races,
        BloodmalletChartKind::SecondaryDistributions,
    ];

    pub fn slug(self) -> &'static str {
        match self {
            Self::Trinkets => "trinkets",
            Self::Races => "races",
            Self::SecondaryDistributions => "secondary_distributions",
        }
    }

    pub fn parse_slug(s: &str) -> Option<Self> {
        match s {
            "trinkets" => Some(Self::Trinkets),
            "races" => Some(Self::Races),
            "secondary_distributions" => Some(Self::SecondaryDistributions),
            _ => None,
        }
    }
}

/// Structured error returned by Bloodmallet URL validation, parsing, guard checks, or cache policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BloodmalletError {
    InvalidKey(String),
    /// Bloodmallet returned HTTP 200 OK with `{"status": "error", "message": "..."}`.
    ApiError {
        status: String,
        message: String,
    },
    /// Payload was HTML (e.g. from the deprecated `.json` viewer route) rather than JSON.
    HtmlPayload,
    ParseError(String),
    SchemaMismatch {
        expected: BloodmalletChartKind,
        found: String,
    },
    /// Attempted to configure a cache TTL shorter than the mandatory 12-hour (`43,200s`) floor.
    CacheTtlTooShort {
        requested_secs: u64,
        min_secs: u64,
    },
}

impl fmt::Display for BloodmalletError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BloodmalletError::InvalidKey(msg) => write!(f, "invalid Bloodmallet chart key: {msg}"),
            BloodmalletError::ApiError { status, message } => {
                write!(f, "Bloodmallet API error (status={status}): {message}")
            }
            BloodmalletError::HtmlPayload => write!(
                f,
                "Bloodmallet returned HTML instead of JSON (use /chart/get/{{chart}}/{{fightStyle}}/{{wowClass}}/{{wowSpec}})"
            ),
            BloodmalletError::ParseError(msg) => write!(f, "invalid Bloodmallet JSON: {msg}"),
            BloodmalletError::SchemaMismatch { expected, found } => write!(
                f,
                "Bloodmallet schema mismatch: expected {}, found {}",
                expected.slug(),
                found
            ),
            BloodmalletError::CacheTtlTooShort {
                requested_secs,
                min_secs,
            } => write!(
                f,
                "Bloodmallet cache TTL {requested_secs}s is below mandatory minimum {min_secs}s (12h)"
            ),
        }
    }
}

impl std::error::Error for BloodmalletError {}

/// Validates a Bloodmallet URL path slug (`fightStyle`, `wowClass`, `wowSpec`):
/// non-empty, <= 64 chars, strictly lowercase ASCII letters, digits, and `_`.
pub fn is_valid_bloodmallet_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 64
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Typed lookup key for `https://bloodmallet.com/chart/get/{chart}/{fightStyle}/{wowClass}/{wowSpec}`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct BloodmalletChartKey {
    pub chart: BloodmalletChartKind,
    pub fight_style: String,
    pub wow_class: String,
    pub wow_spec: String,
}

impl BloodmalletChartKey {
    pub fn new(
        chart: BloodmalletChartKind,
        fight_style: impl Into<String>,
        wow_class: impl Into<String>,
        wow_spec: impl Into<String>,
    ) -> Result<Self, BloodmalletError> {
        let fight_style = fight_style.into();
        let wow_class = wow_class.into();
        let wow_spec = wow_spec.into();
        if !is_valid_bloodmallet_slug(&fight_style) {
            return Err(BloodmalletError::InvalidKey(format!(
                "invalid fight_style '{fight_style}'"
            )));
        }
        if !is_valid_bloodmallet_slug(&wow_class) {
            return Err(BloodmalletError::InvalidKey(format!(
                "invalid wow_class '{wow_class}'"
            )));
        }
        if !is_valid_bloodmallet_slug(&wow_spec) {
            return Err(BloodmalletError::InvalidKey(format!(
                "invalid wow_spec '{wow_spec}'"
            )));
        }
        Ok(Self {
            chart,
            fight_style,
            wow_class,
            wow_spec,
        })
    }

    /// Constructs a `BloodmalletChartKey` from a canonical `engine::wow::WowSpec`.
    /// Note: SimC uses `deathknight`/`demonhunter`, whereas Bloodmallet URLs use
    /// `death_knight`/`demon_hunter`.
    pub fn for_wow_spec(
        chart: BloodmalletChartKind,
        fight_style: &str,
        spec: &WowSpec,
    ) -> Result<Self, BloodmalletError> {
        let bm_class = match spec.class_token {
            "deathknight" => "death_knight",
            "demonhunter" => "demon_hunter",
            other => other,
        };
        Self::new(chart, fight_style, bm_class, spec.spec_token)
    }

    pub fn path(&self) -> String {
        format!(
            "/chart/get/{}/{}/{}/{}",
            self.chart.slug(),
            self.fight_style,
            self.wow_class,
            self.wow_spec
        )
    }

    pub fn url(&self) -> String {
        format!(
            "{}/{}/{}/{}/{}",
            BLOODMALLET_BASE_URL,
            self.chart.slug(),
            self.fight_style,
            self.wow_class,
            self.wow_spec
        )
    }

    /// Filesystem-safe cache stem (`{chart}__{fightStyle}__{wowClass}__{wowSpec}`).
    pub fn cache_stem(&self) -> String {
        format!(
            "{}__{}__{}__{}",
            self.chart.slug(),
            self.fight_style,
            self.wow_class,
            self.wow_spec
        )
    }
}

/// Mandatory cache TTL policy enforcing `>= 12h` (`43,200s`) for Bloodmallet responses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BloodmalletCachePolicy {
    ttl_secs: u64,
}

impl Default for BloodmalletCachePolicy {
    fn default() -> Self {
        Self::default_12h()
    }
}

impl BloodmalletCachePolicy {
    pub fn default_12h() -> Self {
        Self {
            ttl_secs: BLOODMALLET_DEFAULT_CACHE_TTL_SECS,
        }
    }

    /// Creates a cache policy with `ttl_secs`, rejecting any value below `43,200s` (12 hours).
    pub fn new(ttl_secs: u64) -> Result<Self, BloodmalletError> {
        if ttl_secs < BLOODMALLET_MIN_CACHE_TTL_SECS {
            return Err(BloodmalletError::CacheTtlTooShort {
                requested_secs: ttl_secs,
                min_secs: BLOODMALLET_MIN_CACHE_TTL_SECS,
            });
        }
        Ok(Self { ttl_secs })
    }

    pub fn ttl_secs(self) -> u64 {
        self.ttl_secs
    }

    /// Returns true iff an entry fetched at `fetched_at_unix_secs` is still fresh at `now_unix_secs`.
    pub fn is_fresh(self, fetched_at_unix_secs: u64, now_unix_secs: u64) -> bool {
        if now_unix_secs < fetched_at_unix_secs {
            return false;
        }
        let effective_ttl = self.ttl_secs.max(BLOODMALLET_MIN_CACHE_TTL_SECS);
        now_unix_secs - fetched_at_unix_secs < effective_ttl
    }
}

/// SimC execution settings embedded in every valid Bloodmallet chart payload.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BloodmalletSimcSettings {
    pub fight_style: String,
    pub iterations: String,
    pub ptr: String,
    pub simc_hash: String,
    pub target_error: String,
    pub tier: String,
}

/// Common metadata envelope shared across all Bloodmallet chart types.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BloodmalletMeta {
    pub class_id: u32,
    pub spec_id: u32,
    pub data_type: String,
    pub title: String,
    pub subtitle: String,
    pub timestamp: String,
    pub simc_settings: BloodmalletSimcSettings,
}

/// One ranked trinket row projected from `TrinketChart`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RankedTrinket {
    pub rank: usize,
    pub name: String,
    pub item_id: Option<u32>,
    pub item_level: u32,
    pub dps: i64,
    pub active: bool,
    pub source: Option<String>,
}

/// Parsed Bloodmallet `trinkets` chart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrinketChart {
    pub meta: BloodmalletMeta,
    pub sorted_data_keys: Vec<String>,
    pub data: BTreeMap<String, BTreeMap<u32, i64>>,
    pub item_ids: BTreeMap<String, u32>,
    pub data_active: BTreeMap<String, bool>,
    pub data_sources: BTreeMap<String, String>,
    pub simulated_steps: Vec<u32>,
}

impl TrinketChart {
    /// Returns trinkets ranked highest DPS first. When `ilvl` is `Some(level)`, uses that
    /// simulated step (skipping trinkets without that step); when `None`, uses each trinket's
    /// highest simulated item level.
    pub fn ranked_trinkets(&self, ilvl: Option<u32>) -> Vec<RankedTrinket> {
        let mut rows = Vec::new();
        for name in &self.sorted_data_keys {
            let Some(steps) = self.data.get(name) else {
                continue;
            };
            let picked = match ilvl {
                Some(target) => steps.get(&target).map(|&dps| (target, dps)),
                None => steps.iter().next_back().map(|(&lvl, &dps)| (lvl, dps)),
            };
            let Some((item_level, dps)) = picked else {
                continue;
            };
            rows.push(RankedTrinket {
                rank: 0,
                name: name.clone(),
                item_id: self.item_ids.get(name).copied(),
                item_level,
                dps,
                active: self.data_active.get(name).copied().unwrap_or(false),
                source: self.data_sources.get(name).cloned(),
            });
        }
        if ilvl.is_some() {
            rows.sort_by(|a, b| b.dps.cmp(&a.dps).then_with(|| a.name.cmp(&b.name)));
        }
        for (idx, row) in rows.iter_mut().enumerate() {
            row.rank = idx + 1;
        }
        rows
    }

    pub fn by_item_id(&self, item_id: u32, ilvl: Option<u32>) -> Option<RankedTrinket> {
        self.ranked_trinkets(ilvl)
            .into_iter()
            .find(|r| r.item_id == Some(item_id))
    }
}

/// One ranked race row projected from `RaceChart`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RankedRace {
    pub rank: usize,
    pub name: String,
    pub dps: i64,
}

/// Parsed Bloodmallet `races` chart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RaceChart {
    pub meta: BloodmalletMeta,
    pub sorted_data_keys: Vec<String>,
    pub data: BTreeMap<String, i64>,
}

impl RaceChart {
    pub fn ranked_races(&self) -> Vec<RankedRace> {
        let mut out = Vec::new();
        for name in &self.sorted_data_keys {
            if let Some(&dps) = self.data.get(name) {
                out.push(RankedRace {
                    rank: out.len() + 1,
                    name: name.clone(),
                    dps,
                });
            }
        }
        out
    }
}

/// One ranked secondary stat distribution (`crit_haste_mastery_vers`) projected from
/// `SecondaryDistributionChart`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RankedSecondaryDistribution {
    pub rank: usize,
    pub tier: String,
    pub key: String,
    pub crit_pct: u32,
    pub haste_pct: u32,
    pub mastery_pct: u32,
    pub vers_pct: u32,
    pub dps: i64,
}

/// Parses a Bloodmallet secondary distribution key such as `"10_20_40_30"` into
/// `(crit, haste, mastery, vers)`.
pub fn parse_secondary_split(key: &str) -> Option<(u32, u32, u32, u32)> {
    let mut parts = key.split('_');
    let crit = parts.next()?.parse::<u32>().ok()?;
    let haste = parts.next()?.parse::<u32>().ok()?;
    let mastery = parts.next()?.parse::<u32>().ok()?;
    let vers = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((crit, haste, mastery, vers))
}

/// Parsed Bloodmallet `secondary_distributions` chart (polymorphic tier-keyed `sorted_data_keys`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecondaryDistributionChart {
    pub meta: BloodmalletMeta,
    pub sorted_data_keys: BTreeMap<String, Vec<String>>,
    pub data: BTreeMap<String, BTreeMap<String, i64>>,
    pub secondary_sum: Option<u32>,
}

impl SecondaryDistributionChart {
    /// Returns ranked secondary stat distributions for `tier` (defaulting to `meta.simc_settings.tier`
    /// or the first available tier key).
    pub fn ranked_distributions(&self, tier: Option<&str>) -> Vec<RankedSecondaryDistribution> {
        let chosen_tier = tier
            .or_else(|| {
                (!self.meta.simc_settings.tier.is_empty())
                    .then_some(self.meta.simc_settings.tier.as_str())
            })
            .or_else(|| self.sorted_data_keys.keys().next().map(String::as_str));
        let Some(t) = chosen_tier else {
            return Vec::new();
        };
        let (Some(keys), Some(tier_data)) = (self.sorted_data_keys.get(t), self.data.get(t)) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for key in keys {
            if let Some(&dps) = tier_data.get(key) {
                let (crit_pct, haste_pct, mastery_pct, vers_pct) =
                    parse_secondary_split(key).unwrap_or((0, 0, 0, 0));
                out.push(RankedSecondaryDistribution {
                    rank: out.len() + 1,
                    tier: t.to_string(),
                    key: key.clone(),
                    crit_pct,
                    haste_pct,
                    mastery_pct,
                    vers_pct,
                    dps,
                });
            }
        }
        out
    }
}

/// Unified typed Bloodmallet chart payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BloodmalletChart {
    Trinkets(TrinketChart),
    Races(RaceChart),
    SecondaryDistributions(SecondaryDistributionChart),
}

impl BloodmalletChart {
    pub fn kind(&self) -> BloodmalletChartKind {
        match self {
            Self::Trinkets(_) => BloodmalletChartKind::Trinkets,
            Self::Races(_) => BloodmalletChartKind::Races,
            Self::SecondaryDistributions(_) => BloodmalletChartKind::SecondaryDistributions,
        }
    }

    pub fn meta(&self) -> &BloodmalletMeta {
        match self {
            Self::Trinkets(c) => &c.meta,
            Self::Races(c) => &c.meta,
            Self::SecondaryDistributions(c) => &c.meta,
        }
    }

    pub fn simc_hash(&self) -> &str {
        &self.meta().simc_settings.simc_hash
    }
}

/// Mandatory R11 guard: inspects a parsed JSON object for `status == "error"` BEFORE any chart
/// parsing, catching HTTP 200 OK error payloads such as
/// `{"status": "error", "message": "No standard chart with these values found."}`.
pub fn guard_bloodmallet_error_payload(val: &serde_json::Value) -> Result<(), BloodmalletError> {
    if let Some(status) = val.get("status").and_then(|v| v.as_str())
        && status.eq_ignore_ascii_case("error")
    {
        let message = val
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("Bloodmallet returned an error status without a message")
            .to_string();
        return Err(BloodmalletError::ApiError {
            status: status.to_string(),
            message,
        });
    }
    Ok(())
}

/// Parses and validates a Bloodmallet JSON response for `expected_kind`.
///
/// Enforces:
/// 1. Non-HTML JSON object check (rejects deprecated `.json` HTML pages).
/// 2. Mandatory `"status" == "error"` check even on HTTP 200 OK.
/// 3. Polymorphic `sorted_data_keys` & `data` decoding for `trinkets`, `races`, and
///    `secondary_distributions`.
pub fn parse_bloodmallet_chart(
    expected_kind: BloodmalletChartKind,
    bytes: &[u8],
) -> Result<BloodmalletChart, BloodmalletError> {
    let Some(first) = bytes.iter().copied().find(|b| !b.is_ascii_whitespace()) else {
        return Err(BloodmalletError::ParseError(
            "empty Bloodmallet response".into(),
        ));
    };
    if first == b'<' {
        return Err(BloodmalletError::HtmlPayload);
    }
    let val: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|e| BloodmalletError::ParseError(e.to_string()))?;
    if !val.is_object() {
        return Err(BloodmalletError::ParseError(
            "Bloodmallet payload root must be a JSON object".into(),
        ));
    }

    // Mandatory guard: reject {"status":"error", ...} even when HTTP status was 200 OK.
    guard_bloodmallet_error_payload(&val)?;

    let meta: BloodmalletMeta = serde_json::from_value(val.clone())
        .map_err(|e| BloodmalletError::ParseError(format!("metadata envelope: {e}")))?;
    if !meta.data_type.is_empty() && meta.data_type != expected_kind.slug() {
        return Err(BloodmalletError::SchemaMismatch {
            expected: expected_kind,
            found: meta.data_type,
        });
    }

    match expected_kind {
        BloodmalletChartKind::Trinkets => {
            #[derive(Deserialize)]
            struct RawTrinkets {
                sorted_data_keys: Vec<String>,
                data: BTreeMap<String, BTreeMap<String, i64>>,
                #[serde(default)]
                item_ids: BTreeMap<String, u32>,
                #[serde(default)]
                data_active: BTreeMap<String, bool>,
                #[serde(default)]
                data_sources: BTreeMap<String, String>,
                #[serde(default)]
                simulated_steps: Vec<u32>,
            }
            let raw: RawTrinkets = serde_json::from_value(val)
                .map_err(|e| BloodmalletError::ParseError(format!("trinkets chart: {e}")))?;
            let mut data = BTreeMap::new();
            for (item_name, step_map) in raw.data {
                let mut parsed_steps = BTreeMap::new();
                for (ilvl_str, dps) in step_map {
                    let ilvl = ilvl_str.parse::<u32>().map_err(|_| {
                        BloodmalletError::ParseError(format!(
                            "trinket '{item_name}' has non-numeric ilvl key '{ilvl_str}'"
                        ))
                    })?;
                    parsed_steps.insert(ilvl, dps);
                }
                data.insert(item_name, parsed_steps);
            }
            Ok(BloodmalletChart::Trinkets(TrinketChart {
                meta,
                sorted_data_keys: raw.sorted_data_keys,
                data,
                item_ids: raw.item_ids,
                data_active: raw.data_active,
                data_sources: raw.data_sources,
                simulated_steps: raw.simulated_steps,
            }))
        }
        BloodmalletChartKind::Races => {
            #[derive(Deserialize)]
            struct RawRaces {
                sorted_data_keys: Vec<String>,
                data: BTreeMap<String, i64>,
            }
            let raw: RawRaces = serde_json::from_value(val)
                .map_err(|e| BloodmalletError::ParseError(format!("races chart: {e}")))?;
            Ok(BloodmalletChart::Races(RaceChart {
                meta,
                sorted_data_keys: raw.sorted_data_keys,
                data: raw.data,
            }))
        }
        BloodmalletChartKind::SecondaryDistributions => {
            #[derive(Deserialize)]
            struct RawSecondary {
                sorted_data_keys: BTreeMap<String, Vec<String>>,
                data: BTreeMap<String, BTreeMap<String, i64>>,
                #[serde(default)]
                secondary_sum: Option<u32>,
            }
            let raw: RawSecondary = serde_json::from_value(val).map_err(|e| {
                BloodmalletError::ParseError(format!("secondary_distributions chart: {e}"))
            })?;
            Ok(BloodmalletChart::SecondaryDistributions(
                SecondaryDistributionChart {
                    meta,
                    sorted_data_keys: raw.sorted_data_keys,
                    data: raw.data,
                    secondary_sum: raw.secondary_sum,
                },
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE_TRINKETS: &[u8] = br#"{
        "class_id": 4,
        "spec_id": 261,
        "data_type": "trinkets",
        "title": "Trinkets | Subtlety Rogue | Casting Patchwerk",
        "subtitle": "MID2",
        "timestamp": "2026-12-23 03:27",
        "simc_settings": {
            "fight_style": "castingpatchwerk",
            "iterations": "60000",
            "ptr": "0",
            "simc_hash": "518c670",
            "target_error": "0.1",
            "tier": "MID2"
        },
        "simulated_steps": [344, 337, 292],
        "sorted_data_keys": [
            "Voracious Heart of Ula'tek",
            "Algeth'ar Puzzle Box"
        ],
        "item_ids": {
            "Voracious Heart of Ula'tek": 249346,
            "Algeth'ar Puzzle Box": 193701
        },
        "data_active": {
            "Voracious Heart of Ula'tek": false,
            "Algeth'ar Puzzle Box": true
        },
        "data_sources": {
            "Voracious Heart of Ula'tek": "Raid",
            "Algeth'ar Puzzle Box": "Dungeon"
        },
        "data": {
            "Voracious Heart of Ula'tek": {"292": 247100, "344": 258900},
            "Algeth'ar Puzzle Box": {"292": 244154, "344": 253683}
        }
    }"#;

    const FIXTURE_RACES: &[u8] = br#"{
        "class_id": 4,
        "spec_id": 261,
        "data_type": "races",
        "title": "Races | Subtlety Rogue",
        "subtitle": "MID2",
        "timestamp": "2026-12-23 02:39",
        "simc_settings": {
            "fight_style": "castingpatchwerk",
            "iterations": "60000",
            "ptr": "0",
            "simc_hash": "518c670",
            "target_error": "0.1",
            "tier": "MID2"
        },
        "sorted_data_keys": ["Tauren", "Dwarf", "Void Elf"],
        "data": {
            "Tauren": 264774,
            "Dwarf": 264120,
            "Void Elf": 263500
        }
    }"#;

    const FIXTURE_SECONDARY: &[u8] = br#"{
        "class_id": 4,
        "spec_id": 261,
        "data_type": "secondary_distributions",
        "title": "Secondary Distributions | Subtlety Rogue",
        "subtitle": "MID2",
        "timestamp": "2026-12-23 02:48",
        "secondary_sum": 3044,
        "simc_settings": {
            "fight_style": "castingpatchwerk",
            "iterations": "60000",
            "ptr": "0",
            "simc_hash": "518c670",
            "target_error": "0.1",
            "tier": "MID2"
        },
        "sorted_data_keys": {
            "MID2": ["10_20_40_30", "10_40_40_10", "10_10_10_70"]
        },
        "data": {
            "MID2": {
                "10_20_40_30": 245900,
                "10_40_40_10": 244200,
                "10_10_10_70": 238752
            }
        }
    }"#;

    const FIXTURE_HTTP_200_ERROR: &[u8] =
        br#"{"status": "error", "message": "No standard chart with these values found."}"#;

    #[test]
    fn chart_key_url_generation_and_slug_validation() {
        let key = BloodmalletChartKey::new(
            BloodmalletChartKind::Trinkets,
            "castingpatchwerk",
            "rogue",
            "subtlety",
        )
        .unwrap();
        assert_eq!(
            key.url(),
            "https://bloodmallet.com/chart/get/trinkets/castingpatchwerk/rogue/subtlety"
        );
        assert_eq!(
            key.cache_stem(),
            "trinkets__castingpatchwerk__rogue__subtlety"
        );

        let dk_spec = crate::wow::lookup_spec("deathknight", "frost").unwrap();
        let dk_key = BloodmalletChartKey::for_wow_spec(
            BloodmalletChartKind::Races,
            "castingpatchwerk",
            &dk_spec,
        )
        .unwrap();
        assert_eq!(
            dk_key.url(),
            "https://bloodmallet.com/chart/get/races/castingpatchwerk/death_knight/frost"
        );

        // Guard: reject traversal, uppercase, empty, or .json suffixes.
        for bad in [
            "",
            "castingpatchwerk.json",
            "../evil",
            "Rogue",
            "a/b",
            "a b",
        ] {
            assert!(
                BloodmalletChartKey::new(BloodmalletChartKind::Trinkets, bad, "rogue", "subtlety")
                    .is_err(),
                "expected invalid slug '{bad}' to be rejected"
            );
        }
    }

    #[test]
    fn parses_trinkets_races_and_polymorphic_secondary_distributions() {
        let trinkets =
            parse_bloodmallet_chart(BloodmalletChartKind::Trinkets, FIXTURE_TRINKETS).unwrap();
        assert_eq!(trinkets.simc_hash(), "518c670");
        let BloodmalletChart::Trinkets(tc) = trinkets else {
            panic!("expected Trinkets");
        };
        let ranked = tc.ranked_trinkets(Some(344));
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].name, "Voracious Heart of Ula'tek");
        assert_eq!(ranked[0].dps, 258900);
        assert_eq!(ranked[0].item_id, Some(249346));
        assert_eq!(ranked[1].item_id, Some(193701));
        assert!(ranked[1].active);
        assert_eq!(ranked[1].source.as_deref(), Some("Dungeon"));
        assert_eq!(tc.by_item_id(193701, Some(292)).unwrap().dps, 244154);

        let races = parse_bloodmallet_chart(BloodmalletChartKind::Races, FIXTURE_RACES).unwrap();
        let BloodmalletChart::Races(rc) = races else {
            panic!("expected Races");
        };
        let ranked_races = rc.ranked_races();
        assert_eq!(ranked_races.len(), 3);
        assert_eq!(ranked_races[0].name, "Tauren");
        assert_eq!(ranked_races[0].dps, 264774);

        let sec = parse_bloodmallet_chart(
            BloodmalletChartKind::SecondaryDistributions,
            FIXTURE_SECONDARY,
        )
        .unwrap();
        let BloodmalletChart::SecondaryDistributions(sc) = sec else {
            panic!("expected SecondaryDistributions");
        };
        assert_eq!(sc.secondary_sum, Some(3044));
        let dists = sc.ranked_distributions(None);
        assert_eq!(dists.len(), 3);
        assert_eq!(dists[0].tier, "MID2");
        assert_eq!(dists[0].key, "10_20_40_30");
        assert_eq!(
            (
                dists[0].crit_pct,
                dists[0].haste_pct,
                dists[0].mastery_pct,
                dists[0].vers_pct
            ),
            (10, 20, 40, 30)
        );
        assert_eq!(dists[0].dps, 245900);
    }

    #[test]
    fn guard_rejects_http_200_status_error_and_html_payloads() {
        // Real observed hecticaddcleave payload (HTTP 200 OK with status=="error").
        let err = parse_bloodmallet_chart(BloodmalletChartKind::Trinkets, FIXTURE_HTTP_200_ERROR)
            .unwrap_err();
        assert_eq!(
            err,
            BloodmalletError::ApiError {
                status: "error".into(),
                message: "No standard chart with these values found.".into(),
            }
        );

        // Even if a malicious/broken payload contains both status=="error" AND valid-looking
        // trinket fields, the guard MUST still reject it as ApiError (fails if guard removed!).
        let poisoned = br#"{
            "status": "error",
            "message": "Partial error",
            "data_type": "trinkets",
            "sorted_data_keys": ["Box"],
            "data": {"Box": {"344": 250000}}
        }"#;
        let err_poisoned =
            parse_bloodmallet_chart(BloodmalletChartKind::Trinkets, poisoned).unwrap_err();
        assert!(matches!(err_poisoned, BloodmalletError::ApiError { .. }));

        // HTML from deprecated .json route must be rejected as HtmlPayload.
        let html = b"<!DOCTYPE html><html><head><title>Bloodmallet</title></head></html>";
        assert_eq!(
            parse_bloodmallet_chart(BloodmalletChartKind::Trinkets, html).unwrap_err(),
            BloodmalletError::HtmlPayload
        );

        // Schema mismatch guard (races payload parsed as trinkets).
        assert!(matches!(
            parse_bloodmallet_chart(BloodmalletChartKind::Trinkets, FIXTURE_RACES),
            Err(BloodmalletError::SchemaMismatch { .. })
        ));
    }

    #[test]
    fn guard_enforces_minimum_12h_cache_ttl() {
        assert_eq!(BLOODMALLET_MIN_CACHE_TTL_SECS, 43_200);
        // 1 second below 12h MUST fail.
        assert_eq!(
            BloodmalletCachePolicy::new(43_199).unwrap_err(),
            BloodmalletError::CacheTtlTooShort {
                requested_secs: 43_199,
                min_secs: 43_200,
            }
        );
        assert!(BloodmalletCachePolicy::new(0).is_err());

        // Exactly 12h and 24h succeed.
        let p12 = BloodmalletCachePolicy::new(43_200).unwrap();
        assert_eq!(p12.ttl_secs(), 43_200);
        assert!(p12.is_fresh(1_000_000, 1_000_000 + 43_199));
        assert!(!p12.is_fresh(1_000_000, 1_000_000 + 43_200));
        // Future fetched_at (clock skew) is not blindly treated as fresh.
        assert!(!p12.is_fresh(1_000_010, 1_000_000));

        let p24 = BloodmalletCachePolicy::new(24 * 3600).unwrap();
        assert!(p24.is_fresh(1_000_000, 1_000_000 + 43_200));
    }
}
