//! R7 — Raidbots Static JSON CDN (`talents.json`, `equippable-items-full.json`,
//! `enchantments.json`, `bonuses.json`) and Wago Build Discovery (`wago.tools/api/builds`).
//!
//! Pure headless data models, streaming/typed parsers, lookup indexes, and drift detection.
//! Zero UI and zero network access.
use crate::json_scan::Scanner;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fmt;

pub const RAIDBOTS_TALENTS_PATH: &str = "/static/data/live/talents.json";
pub const RAIDBOTS_EQUIPPABLE_FULL_PATH: &str = "/static/data/live/equippable-items-full.json";
pub const RAIDBOTS_ENCHANTMENTS_PATH: &str = "/static/data/live/enchantments.json";
pub const RAIDBOTS_BONUSES_PATH: &str = "/static/data/live/bonuses.json";

pub const RAIDBOTS_TALENTS_URL: &str = "https://www.raidbots.com/static/data/live/talents.json";
pub const RAIDBOTS_EQUIPPABLE_FULL_URL: &str =
    "https://www.raidbots.com/static/data/live/equippable-items-full.json";
pub const RAIDBOTS_ENCHANTMENTS_URL: &str =
    "https://www.raidbots.com/static/data/live/enchantments.json";
pub const RAIDBOTS_BONUSES_URL: &str = "https://www.raidbots.com/static/data/live/bonuses.json";

pub const WAGO_BUILDS_PATH: &str = "/api/builds";
pub const WAGO_BUILDS_URL: &str = "https://wago.tools/api/builds";

/// Default local cache TTL for Raidbots static CDN catalogs (12 hours).
pub const RAIDBOTS_CDN_DEFAULT_TTL_SECS: u64 = 12 * 3600;
/// Default local cache TTL for Wago build discovery manifest (1 hour).
pub const WAGO_BUILDS_DEFAULT_TTL_SECS: u64 = 3600;

/// Structured parse/validation error for R7 Raidbots CDN and Wago build payloads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CdnParseError {
    EmptyPayload,
    UnexpectedRootShape {
        expected: &'static str,
        found: String,
    },
    InvalidJson(String),
    MissingField(&'static str),
    InvalidEntry(String),
}

impl fmt::Display for CdnParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CdnParseError::EmptyPayload => write!(f, "empty CDN payload"),
            CdnParseError::UnexpectedRootShape { expected, found } => {
                write!(f, "expected JSON {expected}, found {found}")
            }
            CdnParseError::InvalidJson(msg) => write!(f, "invalid CDN JSON: {msg}"),
            CdnParseError::MissingField(field) => write!(f, "missing required field `{field}`"),
            CdnParseError::InvalidEntry(msg) => write!(f, "invalid CDN entry: {msg}"),
        }
    }
}

impl std::error::Error for CdnParseError {}

/// Identifies one of the four R7 Raidbots static JSON catalogs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RaidbotsStaticCatalogKind {
    Talents,
    EquippableItemsFull,
    Enchantments,
    Bonuses,
}

impl RaidbotsStaticCatalogKind {
    pub const ALL: [RaidbotsStaticCatalogKind; 4] = [
        RaidbotsStaticCatalogKind::Talents,
        RaidbotsStaticCatalogKind::EquippableItemsFull,
        RaidbotsStaticCatalogKind::Enchantments,
        RaidbotsStaticCatalogKind::Bonuses,
    ];

    pub fn path(self) -> &'static str {
        match self {
            Self::Talents => RAIDBOTS_TALENTS_PATH,
            Self::EquippableItemsFull => RAIDBOTS_EQUIPPABLE_FULL_PATH,
            Self::Enchantments => RAIDBOTS_ENCHANTMENTS_PATH,
            Self::Bonuses => RAIDBOTS_BONUSES_PATH,
        }
    }

    pub fn url(self) -> &'static str {
        match self {
            Self::Talents => RAIDBOTS_TALENTS_URL,
            Self::EquippableItemsFull => RAIDBOTS_EQUIPPABLE_FULL_URL,
            Self::Enchantments => RAIDBOTS_ENCHANTMENTS_URL,
            Self::Bonuses => RAIDBOTS_BONUSES_URL,
        }
    }

    pub fn cache_filename(self) -> &'static str {
        match self {
            Self::Talents => "rb_talents.json",
            Self::EquippableItemsFull => "rb_equippable-items-full.json",
            Self::Enchantments => "rb_enchantments.json",
            Self::Bonuses => "rb_bonuses.json",
        }
    }

    /// Validates raw JSON bytes against the schema for this catalog kind.
    pub fn validate_bytes(self, bytes: &[u8]) -> Result<(), CdnParseError> {
        match self {
            Self::Talents => TalentsCatalog::from_bytes(bytes).map(|_| ()),
            Self::EquippableItemsFull => EquippableItemsFullCatalog::from_bytes(bytes).map(|_| ()),
            Self::Enchantments => EnchantmentsCatalog::from_bytes(bytes).map(|_| ()),
            Self::Bonuses => BonusesCatalog::from_bytes(bytes).map(|_| ()),
        }
    }
}

fn check_root_byte(
    bytes: &[u8],
    expected: u8,
    expected_name: &'static str,
) -> Result<(), CdnParseError> {
    let Some(first) = bytes.iter().copied().find(|b| !b.is_ascii_whitespace()) else {
        return Err(CdnParseError::EmptyPayload);
    };
    if first != expected {
        let found = if first == b'<' {
            "HTML/XML".to_string()
        } else {
            format!("'{}'", first as char)
        };
        return Err(CdnParseError::UnexpectedRootShape {
            expected: expected_name,
            found,
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 1. talents.json
// ---------------------------------------------------------------------------

/// One specialization's trait tree entry from Raidbots `talents.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TalentTreeSpec {
    pub trait_tree_id: u32,
    pub class_name: String,
    pub class_id: u32,
    pub spec_name: String,
    pub spec_id: u32,
    #[serde(default)]
    pub tree_hash: String,
    #[serde(default)]
    pub point_levels: BTreeMap<String, Vec<u32>>,
    #[serde(default)]
    pub class_nodes: Vec<serde_json::Value>,
    #[serde(default)]
    pub spec_nodes: Vec<serde_json::Value>,
    #[serde(default)]
    pub hero_nodes: Vec<serde_json::Value>,
    #[serde(default)]
    pub sub_tree_nodes: Vec<serde_json::Value>,
    #[serde(default)]
    pub full_node_order: Vec<u32>,
}

/// Tree hash drift for a single specialization between two `TalentsCatalog` snapshots.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TalentTreeDrift {
    pub spec_id: u32,
    pub class_name: String,
    pub spec_name: String,
    pub previous_hash: Option<String>,
    pub current_hash: Option<String>,
}

/// Indexed Retail talent tree catalog parsed from Raidbots `talents.json`.
#[derive(Clone, Debug, Default)]
pub struct TalentsCatalog {
    by_spec_id: BTreeMap<u32, TalentTreeSpec>,
}

impl TalentsCatalog {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CdnParseError> {
        check_root_byte(bytes, b'[', "array")?;
        let specs: Vec<TalentTreeSpec> =
            serde_json::from_slice(bytes).map_err(|e| CdnParseError::InvalidJson(e.to_string()))?;
        let mut by_spec_id = BTreeMap::new();
        for spec in specs {
            if spec.spec_id == 0 {
                return Err(CdnParseError::InvalidEntry(
                    "talents.json entry has specId == 0".into(),
                ));
            }
            by_spec_id.insert(spec.spec_id, spec);
        }
        Ok(Self { by_spec_id })
    }

    pub fn spec_count(&self) -> usize {
        self.by_spec_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_spec_id.is_empty()
    }

    pub fn by_spec_id(&self, spec_id: u32) -> Option<&TalentTreeSpec> {
        self.by_spec_id.get(&spec_id)
    }

    pub fn by_class_and_spec(&self, class_name: &str, spec_name: &str) -> Option<&TalentTreeSpec> {
        self.by_spec_id.values().find(|s| {
            s.class_name.eq_ignore_ascii_case(class_name)
                && s.spec_name.eq_ignore_ascii_case(spec_name)
        })
    }

    pub fn tree_hash(&self, spec_id: u32) -> Option<&str> {
        self.by_spec_id.get(&spec_id).map(|s| s.tree_hash.as_str())
    }

    pub fn full_node_order(&self, spec_id: u32) -> Option<&[u32]> {
        self.by_spec_id
            .get(&spec_id)
            .map(|s| s.full_node_order.as_slice())
    }

    pub fn iter(&self) -> impl Iterator<Item = &TalentTreeSpec> {
        self.by_spec_id.values()
    }

    /// Compares `self` (previous) against `newer` and returns every spec whose `treeHash`
    /// changed, was added, or was removed.
    pub fn tree_hash_drift(&self, newer: &TalentsCatalog) -> Vec<TalentTreeDrift> {
        let mut drifts = Vec::new();
        for (spec_id, new_spec) in &newer.by_spec_id {
            match self.by_spec_id.get(spec_id) {
                Some(old_spec) if old_spec.tree_hash == new_spec.tree_hash => {}
                Some(old_spec) => drifts.push(TalentTreeDrift {
                    spec_id: *spec_id,
                    class_name: new_spec.class_name.clone(),
                    spec_name: new_spec.spec_name.clone(),
                    previous_hash: Some(old_spec.tree_hash.clone()),
                    current_hash: Some(new_spec.tree_hash.clone()),
                }),
                None => drifts.push(TalentTreeDrift {
                    spec_id: *spec_id,
                    class_name: new_spec.class_name.clone(),
                    spec_name: new_spec.spec_name.clone(),
                    previous_hash: None,
                    current_hash: Some(new_spec.tree_hash.clone()),
                }),
            }
        }
        for (spec_id, old_spec) in &self.by_spec_id {
            if !newer.by_spec_id.contains_key(spec_id) {
                drifts.push(TalentTreeDrift {
                    spec_id: *spec_id,
                    class_name: old_spec.class_name.clone(),
                    spec_name: old_spec.spec_name.clone(),
                    previous_hash: Some(old_spec.tree_hash.clone()),
                    current_hash: None,
                });
            }
        }
        drifts
    }
}

// ---------------------------------------------------------------------------
// 2. equippable-items-full.json (streaming zero-allocation Scanner)
// ---------------------------------------------------------------------------

/// Static item record from Raidbots `equippable-items-full.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FullEquippableItem {
    pub id: u32,
    pub name: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub quality: u32,
    #[serde(default)]
    pub item_class: u32,
    #[serde(default)]
    pub item_subclass: u32,
    #[serde(default)]
    pub inventory_type: u32,
    #[serde(default)]
    pub item_level: u32,
    #[serde(default)]
    pub expansion: i32,
}

fn scan_u32_or_null(s: &mut Scanner<'_>) -> Result<u32, String> {
    s.skip_ws();
    if s.peek() == Some(b'n') {
        s.skip_value()?;
        Ok(0)
    } else {
        s.read_u32()
    }
}

fn scan_i32_or_null(s: &mut Scanner<'_>) -> Result<i32, String> {
    s.skip_ws();
    if s.peek() == Some(b'n') {
        s.skip_value()?;
        Ok(0)
    } else {
        s.read_i32()
    }
}

fn scan_opt_string_or_null(s: &mut Scanner<'_>) -> Result<Option<String>, String> {
    s.skip_ws();
    if s.peek() == Some(b'n') {
        s.skip_value()?;
        Ok(None)
    } else {
        s.read_string().map(Some)
    }
}

/// Compact, sorted item catalog parsed from Raidbots `equippable-items-full.json`
/// in a single selective pass using `json_scan::Scanner`.
#[derive(Clone, Debug, Default)]
pub struct EquippableItemsFullCatalog {
    items: Vec<(u32, FullEquippableItem)>,
}

impl EquippableItemsFullCatalog {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CdnParseError> {
        check_root_byte(bytes, b'[', "array")?;
        let cap = (bytes.len() / 220).min(131_072);
        let mut items: Vec<(u32, FullEquippableItem)> = Vec::with_capacity(cap);
        let mut strictly_sorted = true;
        let mut prev_id: Option<u32> = None;

        let mut sc = Scanner::new(bytes);
        sc.read_array(|_, s| {
            let mut id: Option<u32> = None;
            let mut name: Option<String> = None;
            let mut icon: Option<String> = None;
            let mut quality = 0u32;
            let mut item_class = 0u32;
            let mut item_subclass = 0u32;
            let mut inventory_type = 0u32;
            let mut item_level = 0u32;
            let mut expansion = 0i32;

            s.read_object(|key, s| match key {
                b"id" => {
                    id = Some(s.read_u32()?);
                    Ok(())
                }
                b"name" => {
                    name = Some(s.read_string()?);
                    Ok(())
                }
                b"icon" => {
                    icon = scan_opt_string_or_null(s)?;
                    Ok(())
                }
                b"quality" => {
                    quality = scan_u32_or_null(s)?;
                    Ok(())
                }
                b"itemClass" => {
                    item_class = scan_u32_or_null(s)?;
                    Ok(())
                }
                b"itemSubClass" => {
                    item_subclass = scan_u32_or_null(s)?;
                    Ok(())
                }
                b"inventoryType" => {
                    inventory_type = scan_u32_or_null(s)?;
                    Ok(())
                }
                b"itemLevel" => {
                    item_level = scan_u32_or_null(s)?;
                    Ok(())
                }
                b"expansion" => {
                    expansion = scan_i32_or_null(s)?;
                    Ok(())
                }
                _ => s.skip_value(),
            })?;

            let id = id.ok_or_else(|| "missing field `id`".to_string())?;
            let name = name.ok_or_else(|| "missing field `name`".to_string())?;
            if let Some(prev) = prev_id
                && id <= prev
            {
                strictly_sorted = false;
            }
            prev_id = Some(id);
            items.push((
                id,
                FullEquippableItem {
                    id,
                    name,
                    icon,
                    quality,
                    item_class,
                    item_subclass,
                    inventory_type,
                    item_level,
                    expansion,
                },
            ));
            Ok(())
        })
        .map_err(CdnParseError::InvalidJson)?;
        sc.expect_eof().map_err(CdnParseError::InvalidJson)?;

        if !strictly_sorted {
            items.sort_by_key(|(id, _)| *id);
            let mut deduped: Vec<(u32, FullEquippableItem)> = Vec::with_capacity(items.len());
            for entry in items {
                if let Some(last) = deduped.last_mut()
                    && last.0 == entry.0
                {
                    *last = entry;
                } else {
                    deduped.push(entry);
                }
            }
            items = deduped;
        }

        Ok(Self { items })
    }

    pub fn get(&self, item_id: u32) -> Option<&FullEquippableItem> {
        let idx = self
            .items
            .binary_search_by_key(&item_id, |(k, _)| *k)
            .ok()?;
        Some(&self.items[idx].1)
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

// ---------------------------------------------------------------------------
// 3. enchantments.json
// ---------------------------------------------------------------------------

/// Equipment slot/class bitmask requirements for an enchantment or weapon rune.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnchantEquipRequirements {
    #[serde(default)]
    pub item_class: u32,
    #[serde(default)]
    pub item_sub_class_mask: u64,
    #[serde(default)]
    pub inv_type_mask: u64,
}

impl EnchantEquipRequirements {
    /// Returns true iff an item with `(item_class, item_subclass, inventory_type)` satisfies
    /// this enchantment's equip requirements.
    pub fn matches_item(self, item_class: u32, item_subclass: u32, inventory_type: u32) -> bool {
        if self.item_class != 0 && self.item_class != item_class {
            return false;
        }
        if self.item_sub_class_mask != 0
            && (item_subclass >= 64 || (self.item_sub_class_mask & (1u64 << item_subclass)) == 0)
        {
            return false;
        }
        if self.inv_type_mask != 0
            && (inventory_type >= 64 || (self.inv_type_mask & (1u64 << inventory_type)) == 0)
        {
            return false;
        }
        true
    }
}

/// One enchantment or rune record from Raidbots `enchantments.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnchantmentRecord {
    pub id: u32,
    pub display_name: String,
    #[serde(default)]
    pub spell_id: u32,
    #[serde(default)]
    pub spell_icon: Option<String>,
    #[serde(default)]
    pub tokenized_name: String,
    #[serde(default)]
    pub equip_requirements: Option<EnchantEquipRequirements>,
    #[serde(default)]
    pub category_id: Option<u32>,
    #[serde(default)]
    pub category_name: Option<String>,
}

/// Indexed enchantment/rune catalog parsed from Raidbots `enchantments.json`.
#[derive(Clone, Debug, Default)]
pub struct EnchantmentsCatalog {
    records: Vec<EnchantmentRecord>,
    by_id: HashMap<u32, usize>,
    by_spell_id: HashMap<u32, usize>,
    by_tokenized: HashMap<String, usize>,
}

impl EnchantmentsCatalog {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CdnParseError> {
        check_root_byte(bytes, b'[', "array")?;
        let records: Vec<EnchantmentRecord> =
            serde_json::from_slice(bytes).map_err(|e| CdnParseError::InvalidJson(e.to_string()))?;
        let mut by_id = HashMap::with_capacity(records.len());
        let mut by_spell_id = HashMap::with_capacity(records.len());
        let mut by_tokenized = HashMap::with_capacity(records.len());
        for (idx, rec) in records.iter().enumerate() {
            by_id.insert(rec.id, idx);
            if rec.spell_id != 0 {
                by_spell_id.entry(rec.spell_id).or_insert(idx);
            }
            if !rec.tokenized_name.is_empty() {
                by_tokenized
                    .entry(rec.tokenized_name.to_ascii_lowercase())
                    .or_insert(idx);
            }
        }
        Ok(Self {
            records,
            by_id,
            by_spell_id,
            by_tokenized,
        })
    }

    pub fn by_id(&self, id: u32) -> Option<&EnchantmentRecord> {
        self.by_id.get(&id).map(|&i| &self.records[i])
    }

    pub fn by_spell_id(&self, spell_id: u32) -> Option<&EnchantmentRecord> {
        self.by_spell_id.get(&spell_id).map(|&i| &self.records[i])
    }

    pub fn by_tokenized_name(&self, name: &str) -> Option<&EnchantmentRecord> {
        self.by_tokenized
            .get(&name.trim().to_ascii_lowercase())
            .map(|&i| &self.records[i])
    }

    pub fn by_category(&self, category_name: &str) -> Vec<&EnchantmentRecord> {
        self.records
            .iter()
            .filter(|r| {
                r.category_name
                    .as_deref()
                    .is_some_and(|c| c.eq_ignore_ascii_case(category_name))
            })
            .collect()
    }

    pub fn matching_item(
        &self,
        item_class: u32,
        item_subclass: u32,
        inventory_type: u32,
    ) -> Vec<&EnchantmentRecord> {
        self.records
            .iter()
            .filter(|r| {
                r.equip_requirements
                    .is_some_and(|req| req.matches_item(item_class, item_subclass, inventory_type))
            })
            .collect()
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}

// ---------------------------------------------------------------------------
// 4. bonuses.json
// ---------------------------------------------------------------------------

/// One raw stat modifier entry inside a Raidbots `bonuses.json` record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BonusRawStat {
    #[serde(default)]
    pub stat: u32,
    #[serde(default)]
    pub amount: i64,
    #[serde(default)]
    pub name: String,
}

/// One bonus ID entry from Raidbots `bonuses.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BonusRecord {
    pub id: u32,
    #[serde(default)]
    pub raw_stats: Vec<BonusRawStat>,
    #[serde(default)]
    pub stats: Option<String>,
    #[serde(default)]
    pub tag: Option<String>,
}

/// Indexed bonus ID catalog parsed from Raidbots `bonuses.json`.
#[derive(Clone, Debug, Default)]
pub struct BonusesCatalog {
    by_id: HashMap<u32, BonusRecord>,
}

impl BonusesCatalog {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CdnParseError> {
        check_root_byte(bytes, b'{', "object")?;
        let raw_map: HashMap<String, BonusRecord> =
            serde_json::from_slice(bytes).map_err(|e| CdnParseError::InvalidJson(e.to_string()))?;
        let mut by_id = HashMap::with_capacity(raw_map.len());
        for (key, rec) in raw_map {
            let parsed_key = key.parse::<u32>().map_err(|_| {
                CdnParseError::InvalidEntry(format!("non-numeric bonus key '{key}'"))
            })?;
            if rec.id != parsed_key {
                return Err(CdnParseError::InvalidEntry(format!(
                    "bonus key '{parsed_key}' does not match record id '{}'",
                    rec.id
                )));
            }
            by_id.insert(parsed_key, rec);
        }
        Ok(Self { by_id })
    }

    pub fn get(&self, bonus_id: u32) -> Option<&BonusRecord> {
        self.by_id.get(&bonus_id)
    }

    pub fn by_tag(&self, tag: &str) -> Vec<&BonusRecord> {
        let mut out: Vec<&BonusRecord> = self
            .by_id
            .values()
            .filter(|r| {
                r.tag
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case(tag))
            })
            .collect();
        out.sort_by_key(|r| r.id);
        out
    }

    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }
}

// ---------------------------------------------------------------------------
// 5. wago.tools/api/builds
// ---------------------------------------------------------------------------

fn deserialize_bool_or_int<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    match val {
        serde_json::Value::Bool(b) => Ok(b),
        serde_json::Value::Number(n) => Ok(n.as_i64().unwrap_or(0) != 0),
        serde_json::Value::Null => Ok(false),
        serde_json::Value::String(s) => Ok(s == "1" || s.eq_ignore_ascii_case("true")),
        other => Err(serde::de::Error::custom(format!(
            "expected bool or 0/1 for is_bgdl, got {other}"
        ))),
    }
}

/// One build row from `https://wago.tools/api/builds`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WagoBuildRow {
    pub product: String,
    pub version: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub build_config: Option<String>,
    #[serde(default)]
    pub product_config: Option<String>,
    #[serde(default)]
    pub cdn_config: Option<String>,
    #[serde(default, deserialize_with = "deserialize_bool_or_int")]
    pub is_bgdl: bool,
}

/// Detected build version drift for a single WoW product slug.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WagoBuildDrift {
    pub product: String,
    pub previous_version: Option<String>,
    pub current_version: Option<String>,
    pub current_created_at: Option<String>,
}

/// WoW build discovery catalog parsed from `https://wago.tools/api/builds`.
#[derive(Clone, Debug, Default)]
pub struct WagoBuildsCatalog {
    by_product: BTreeMap<String, Vec<WagoBuildRow>>,
}

impl WagoBuildsCatalog {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CdnParseError> {
        check_root_byte(bytes, b'{', "object")?;
        let by_product: BTreeMap<String, Vec<WagoBuildRow>> =
            serde_json::from_slice(bytes).map_err(|e| CdnParseError::InvalidJson(e.to_string()))?;
        Ok(Self { by_product })
    }

    pub fn products(&self) -> Vec<&str> {
        self.by_product.keys().map(String::as_str).collect()
    }

    pub fn builds_for(&self, product: &str) -> &[WagoBuildRow] {
        self.by_product
            .get(product)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Returns the newest build row for `product` (ordered by `created_at` descending,
    /// preserving first-row tie-break order from `wago.tools/api/builds`).
    pub fn latest_for(&self, product: &str) -> Option<&WagoBuildRow> {
        let rows = self.by_product.get(product)?;
        let mut best: Option<&WagoBuildRow> = None;
        for row in rows {
            match best {
                None => best = Some(row),
                Some(cur) if row.created_at > cur.created_at => best = Some(row),
                _ => {}
            }
        }
        best
    }

    /// Latest Retail Live (`wow`) build.
    pub fn latest_retail(&self) -> Option<&WagoBuildRow> {
        self.latest_for("wow")
    }

    /// Latest Retail PTR build (`wowxptr` preferred, falling back to `wowt`).
    pub fn latest_ptr(&self) -> Option<&WagoBuildRow> {
        self.latest_for("wowxptr")
            .or_else(|| self.latest_for("wowt"))
    }

    /// Detects latest-version drift across `products` between `self` (previous) and `newer`.
    pub fn detect_drift(
        &self,
        newer: &WagoBuildsCatalog,
        products: &[&str],
    ) -> Vec<WagoBuildDrift> {
        let mut out = Vec::new();
        for &product in products {
            let prev = self.latest_for(product).map(|r| r.version.as_str());
            let cur_row = newer.latest_for(product);
            let cur = cur_row.map(|r| r.version.as_str());
            if prev != cur {
                out.push(WagoBuildDrift {
                    product: product.to_string(),
                    previous_version: prev.map(ToString::to_string),
                    current_version: cur.map(ToString::to_string),
                    current_created_at: cur_row.map(|r| r.created_at.clone()),
                });
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE_TALENTS: &[u8] = br#"[
        {
            "traitTreeId": 793,
            "className": "Druid",
            "classId": 11,
            "specName": "Balance",
            "specId": 102,
            "treeHash": "4330dca1f4084b8ff5e0acf316a7bc0c",
            "pointLevels": {
                "class": [10, 12, 82, 85, 88],
                "spec": [11, 13, 83, 86, 89],
                "hero": [71, 72, 73]
            },
            "classNodes": [{"id": 1001, "name": "Starfire"}],
            "specNodes": [{"id": 2001, "name": "Eclipse"}],
            "heroNodes": [{"id": 3001, "name": "Keeper of the Grove"}],
            "subTreeNodes": [{"id": 4001}],
            "fullNodeOrder": [1001, 2001, 3001, 4001]
        },
        {
            "traitTreeId": 852,
            "className": "Rogue",
            "classId": 4,
            "specName": "Subtlety",
            "specId": 261,
            "treeHash": "99aa11bb22cc33dd44ee55ff66778899",
            "pointLevels": {
                "class": [10, 82, 85, 88],
                "spec": [11, 83, 86, 89]
            },
            "classNodes": [],
            "specNodes": [],
            "heroNodes": [],
            "subTreeNodes": [],
            "fullNodeOrder": [10, 20, 30]
        }
    ]"#;

    const FIXTURE_EQUIPPABLE_FULL: &[u8] = br#"[
        {
            "id": 25,
            "name": "Worn Shortsword",
            "icon": "inv_sword_04",
            "quality": 1,
            "itemClass": 2,
            "itemSubClass": 7,
            "inventoryType": 21,
            "itemLevel": 1,
            "expansion": 0,
            "unusedNested": {"deep": [1, 2, 3]}
        },
        {
            "id": 193701,
            "name": "Algeth'ar Puzzle Box",
            "icon": "inv_misc_enggizmos_41",
            "quality": 4,
            "itemClass": 4,
            "itemSubClass": 0,
            "inventoryType": 12,
            "itemLevel": 344,
            "expansion": 11
        }
    ]"#;

    const FIXTURE_ENCHANTMENTS: &[u8] = br#"[
        {
            "id": 3368,
            "displayName": "Rune of the Fallen Crusader",
            "spellId": 53344,
            "spellIcon": "spell_holy_blessingofstrength",
            "tokenizedName": "rune_of_the_fallen_crusader",
            "equipRequirements": {
                "itemClass": 2,
                "itemSubClassMask": 189939,
                "invTypeMask": 0
            },
            "categoryId": 210,
            "categoryName": "Runes"
        },
        {
            "id": 7454,
            "displayName": "Enchant Ring - Radiant Critical Strike",
            "spellId": 445320,
            "spellIcon": "inv_misc_enchantedscroll",
            "tokenizedName": "enchant_ring_radiant_critical_strike",
            "equipRequirements": {
                "itemClass": 4,
                "itemSubClassMask": 0,
                "invTypeMask": 2048
            },
            "categoryId": 220,
            "categoryName": "Ring"
        }
    ]"#;

    const FIXTURE_BONUSES: &[u8] = br#"{
        "1": {
            "id": 1,
            "rawStats": [{"stat": 7, "amount": 15789, "name": "Sta"}],
            "stats": "100% Sta [1.5789]",
            "tag": "Heroic"
        },
        "4795": {
            "id": 4795,
            "rawStats": [],
            "tag": "Mythic",
            "upgrade": {"seasonId": 37, "level": 1, "max": 6}
        }
    }"#;

    const FIXTURE_WAGO_BUILDS: &[u8] = br#"{
        "wow": [
            {
                "product": "wow",
                "version": "12.1.7.71586",
                "created_at": "2026-12-18 22:52:02",
                "build_config": "33705b012b953d21be161436f5bdec70",
                "product_config": "abc123",
                "cdn_config": "def456",
                "is_bgdl": false
            },
            {
                "product": "wow",
                "version": "12.1.7.71200",
                "created_at": "2026-12-01 10:00:00",
                "build_config": "11111111111111111111111111111111",
                "product_config": "old123",
                "cdn_config": "old456",
                "is_bgdl": 0
            }
        ],
        "wowt": [
            {
                "product": "wowt",
                "version": "12.1.7.71238",
                "created_at": "2026-12-01 21:49:02",
                "build_config": "22222222222222222222222222222222",
                "is_bgdl": false
            }
        ],
        "wowxptr": [
            {
                "product": "wowxptr",
                "version": "12.2.0.71601",
                "created_at": "2026-12-22 20:14:03",
                "build_config": "44444444444444444444444444444444",
                "is_bgdl": 1
            }
        ],
        "wow_classic": [
            {
                "product": "wow_classic",
                "version": "5.5.4.71317",
                "created_at": "2026-12-05 01:53:05",
                "build_config": "55555555555555555555555555555555",
                "is_bgdl": false
            }
        ]
    }"#;

    #[test]
    fn talents_catalog_parses_spec_fixture_and_detects_tree_hash_drift() {
        let cat = TalentsCatalog::from_bytes(FIXTURE_TALENTS).unwrap();
        assert_eq!(cat.spec_count(), 2);

        let bal = cat.by_spec_id(102).unwrap();
        assert_eq!(bal.trait_tree_id, 793);
        assert_eq!(bal.class_name, "Druid");
        assert_eq!(bal.spec_name, "Balance");
        assert_eq!(cat.tree_hash(102), Some("4330dca1f4084b8ff5e0acf316a7bc0c"));
        assert_eq!(
            cat.full_node_order(102),
            Some(&[1001, 2001, 3001, 4001][..])
        );
        assert_eq!(bal.point_levels["class"], vec![10, 12, 82, 85, 88]);
        assert!(cat.by_class_and_spec("druid", "balance").is_some());

        // Guard: non-array or zero specId must be rejected.
        assert!(matches!(
            TalentsCatalog::from_bytes(b"{}"),
            Err(CdnParseError::UnexpectedRootShape { .. })
        ));
        assert!(matches!(
            TalentsCatalog::from_bytes(
                br#"[{"traitTreeId":1,"className":"A","classId":1,"specName":"B","specId":0}]"#
            ),
            Err(CdnParseError::InvalidEntry(_))
        ));

        // Drift detection: Balance hash changes, Subtlety stays same.
        let updated_json = String::from_utf8(FIXTURE_TALENTS.to_vec())
            .unwrap()
            .replace(
                "4330dca1f4084b8ff5e0acf316a7bc0c",
                "ffffffffffffffffffffffffffffffff",
            );
        let newer = TalentsCatalog::from_bytes(updated_json.as_bytes()).unwrap();
        let drifts = cat.tree_hash_drift(&newer);
        assert_eq!(drifts.len(), 1);
        assert_eq!(drifts[0].spec_id, 102);
        assert_eq!(
            drifts[0].previous_hash.as_deref(),
            Some("4330dca1f4084b8ff5e0acf316a7bc0c")
        );
        assert_eq!(
            drifts[0].current_hash.as_deref(),
            Some("ffffffffffffffffffffffffffffffff")
        );
    }

    #[test]
    fn equippable_items_full_scanner_handles_unsorted_and_lookup() {
        let cat = EquippableItemsFullCatalog::from_bytes(FIXTURE_EQUIPPABLE_FULL).unwrap();
        assert_eq!(cat.len(), 2);
        let sword = cat.get(25).unwrap();
        assert_eq!(sword.name, "Worn Shortsword");
        assert_eq!(sword.icon.as_deref(), Some("inv_sword_04"));
        assert_eq!(sword.item_class, 2);
        assert_eq!(sword.item_subclass, 7);
        assert_eq!(sword.inventory_type, 21);
        assert_eq!(sword.item_level, 1);

        let trinket = cat.get(193701).unwrap();
        assert_eq!(trinket.name, "Algeth'ar Puzzle Box");
        assert_eq!(trinket.item_level, 344);
        assert_eq!(cat.get(999_999), None);

        // Guard: HTML response rejected.
        assert!(matches!(
            EquippableItemsFullCatalog::from_bytes(b"<!DOCTYPE html><html></html>"),
            Err(CdnParseError::UnexpectedRootShape { .. })
        ));
    }

    #[test]
    fn equippable_items_full_accepts_negative_expansion_and_rejects_malformed() {
        let fixture = br#"[
            {
                "id": 9001,
                "name": "Legacy Test Relic",
                "icon": "inv_misc_questionmark",
                "quality": 4,
                "itemClass": 4,
                "itemSubClass": 0,
                "inventoryType": 12,
                "itemLevel": 1,
                "expansion": -3
            },
            {
                "id": 9002,
                "name": "Classic Item",
                "expansion": 0
            },
            {
                "id": 9003,
                "name": "Midnight Item",
                "expansion": 12
            },
            {
                "id": 9004,
                "name": "Null Expansion Item",
                "expansion": null
            }
        ]"#;
        let cat = EquippableItemsFullCatalog::from_bytes(fixture).unwrap();
        assert_eq!(cat.len(), 4);
        assert_eq!(cat.get(9001).unwrap().expansion, -3);
        assert_eq!(cat.get(9002).unwrap().expansion, 0);
        assert_eq!(cat.get(9003).unwrap().expansion, 12);
        assert_eq!(cat.get(9004).unwrap().expansion, 0);

        for bad in [
            &br#"[{"id": 1, "name": "Bad", "expansion": "minus3"}]"#[..],
            &br#"[{"id": 1, "name": "Bad", "expansion": -3.5}]"#[..],
            &br#"[{"id": 1, "name": "Bad", "expansion": -}]"#[..],
            &br#"[{"id": 1, "name": "Bad", "expansion": +3}]"#[..],
        ] {
            assert!(
                matches!(
                    EquippableItemsFullCatalog::from_bytes(bad),
                    Err(CdnParseError::InvalidJson(_))
                ),
                "expected InvalidJson for {:?}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn enchantments_catalog_indexes_by_id_spell_token_and_slot_bitmasks() {
        let cat = EnchantmentsCatalog::from_bytes(FIXTURE_ENCHANTMENTS).unwrap();
        assert_eq!(cat.len(), 2);

        let rune = cat.by_id(3368).unwrap();
        assert_eq!(rune.display_name, "Rune of the Fallen Crusader");
        assert_eq!(rune.spell_id, 53344);
        assert_eq!(cat.by_spell_id(53344).map(|r| r.id), Some(3368));
        assert_eq!(
            cat.by_tokenized_name("RUNE_OF_THE_FALLEN_CRUSADER")
                .map(|r| r.id),
            Some(3368)
        );
        assert_eq!(cat.by_category("Runes").len(), 1);

        // Bitmask check: 189939 has bit 7 set (1 << 7 = 128; 189939 & 128 == 128) -> matches sword (class 2, subclass 7).
        let sword_matches = cat.matching_item(2, 7, 21);
        assert_eq!(sword_matches.len(), 1);
        assert_eq!(sword_matches[0].id, 3368);

        // Ring enchant has invTypeMask 2048 = 1 << 11 (inventoryType 11 = Finger).
        let ring_matches = cat.matching_item(4, 0, 11);
        assert_eq!(ring_matches.len(), 1);
        assert_eq!(ring_matches[0].id, 7454);
        assert!(cat.matching_item(4, 0, 12).is_empty());
    }

    #[test]
    fn bonuses_catalog_validates_key_id_parity_and_indexes_tags() {
        let cat = BonusesCatalog::from_bytes(FIXTURE_BONUSES).unwrap();
        assert_eq!(cat.len(), 2);

        let b1 = cat.get(1).unwrap();
        assert_eq!(b1.tag.as_deref(), Some("Heroic"));
        assert_eq!(b1.stats.as_deref(), Some("100% Sta [1.5789]"));
        assert_eq!(b1.raw_stats.len(), 1);
        assert_eq!(b1.raw_stats[0].stat, 7);
        assert_eq!(b1.raw_stats[0].amount, 15789);
        assert_eq!(cat.by_tag("heroic").len(), 1);

        // Guard: mismatched key vs id must fail.
        let bad = br#"{"1": {"id": 2, "rawStats": []}}"#;
        assert!(matches!(
            BonusesCatalog::from_bytes(bad),
            Err(CdnParseError::InvalidEntry(_))
        ));
        // Guard: top-level array rejected.
        assert!(matches!(
            BonusesCatalog::from_bytes(b"[]"),
            Err(CdnParseError::UnexpectedRootShape { .. })
        ));
    }

    #[test]
    fn wago_builds_catalog_resolves_latest_builds_and_detects_drift() {
        let cat = WagoBuildsCatalog::from_bytes(FIXTURE_WAGO_BUILDS).unwrap();
        assert_eq!(cat.latest_retail().unwrap().version, "12.1.7.71586");
        assert_eq!(cat.latest_ptr().unwrap().version, "12.2.0.71601");
        assert!(cat.latest_ptr().unwrap().is_bgdl);
        assert_eq!(cat.latest_for("wowt").unwrap().version, "12.1.7.71238");
        assert_eq!(
            cat.latest_for("wow_classic").unwrap().version,
            "5.5.4.71317"
        );
        assert_eq!(cat.builds_for("wow").len(), 2);

        let updated = String::from_utf8(FIXTURE_WAGO_BUILDS.to_vec())
            .unwrap()
            .replace("12.1.7.71586", "12.1.7.71999");
        let newer = WagoBuildsCatalog::from_bytes(updated.as_bytes()).unwrap();
        let drift = cat.detect_drift(&newer, &["wow", "wowxptr", "wowt"]);
        assert_eq!(drift.len(), 1);
        assert_eq!(drift[0].product, "wow");
        assert_eq!(drift[0].previous_version.as_deref(), Some("12.1.7.71586"));
        assert_eq!(drift[0].current_version.as_deref(), Some("12.1.7.71999"));
    }
}
