//! Single-parse Raidbots static catalog (`rb_instances.json` + `rb_equippable-items.json`).
//!
//! Unifies item-database lookups (`ItemDb`), per-item equip metadata (`ItemMeta`), and
//! Droptimizer candidate generation behind one immutable `RaidbotsCatalog` parsed once via the
//! zero-allocation selective `json_scan::Scanner`, with consistent active-season raid/delve
//! filtering and World Boss exclusion across every projection.
use crate::items::{ItemDb, ItemInfo, SourceKind};
use crate::json_scan::Scanner;
use crate::protocol::{DropCandidate, DroptimizerPool};
use crate::simc_profile::{
    ItemLimit, ItemMeta, ParsedSimc, inv_type_to_slot, parse_season_number, spec_dual_wields,
    spec_primary_stats, spec_uses_caster_offhand, spec_uses_shield, spec_weapon_subclasses,
};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

#[derive(Clone, Debug)]
struct CatalogDropItem {
    id: u32,
    name: String,
    item_class: u32,
    item_subclass: u32,
    inventory_type: u32,
    socket_count: usize,
    max_fixed_ilvl: Option<u32>,
    stat_ids: Vec<u32>,
    specs: Vec<u32>,
    allowable_classes: Vec<u32>,
    source: String,
    boss: String,
    mplus_dungeon: Option<String>,
}

/// Immutable Raidbots catalog parsed once from `rb_instances.json` and `rb_equippable-items.json`.
#[derive(Clone)]
pub struct RaidbotsCatalog {
    item_db: ItemDb,
    item_meta: HashMap<u32, ItemMeta>,
    drop_items: Vec<CatalogDropItem>,
    has_instances: bool,
    instances_error: Option<String>,
}

#[derive(Default)]
struct InstanceIndex {
    inst_name: HashMap<i64, String>,
    enc_name: HashMap<(i64, i64), String>,
    active_raid_ids: HashSet<i64>,
    active_delve_ids: HashSet<i64>,
}

fn parse_instances(inst_bytes: &[u8]) -> Result<InstanceIndex, String> {
    #[derive(Deserialize)]
    struct Inst {
        id: i64,
        name: String,
        #[serde(default, rename = "type")]
        kind: String,
        #[serde(default)]
        encounters: Vec<Enc>,
    }
    #[derive(Deserialize)]
    struct Enc {
        id: i64,
        name: String,
    }

    let insts: Vec<Inst> =
        serde_json::from_slice(inst_bytes).map_err(|e| format!("parse rb_instances.json: {e}"))?;
    let mut inst_name: HashMap<i64, String> = HashMap::with_capacity(insts.len());
    let mut enc_name: HashMap<(i64, i64), String> = HashMap::new();
    let mut active_raid_ids: HashSet<i64> = HashSet::new();
    let mut active_delve_ids: HashSet<i64> = HashSet::new();

    // Determine latest seasonal raid grouping (e.g. `-102` "Season 2 Raids") and delve season
    // (e.g. `-98` "Delves Season 2") when present so prior-season raids/delves and World Bosses
    // are consistently excluded across both `ItemDb` and Droptimizer candidate pools.
    let latest_raid_season = insts
        .iter()
        .filter(|i| i.id < 0 && i.kind.contains("raid"))
        .filter_map(|i| parse_season_number(&i.name))
        .max();
    let latest_raid_encounters: HashSet<i64> = if let Some(max_s) = latest_raid_season {
        insts
            .iter()
            .filter(|i| {
                i.id < 0 && i.kind.contains("raid") && parse_season_number(&i.name) == Some(max_s)
            })
            .flat_map(|i| i.encounters.iter().map(|e| e.id))
            .collect()
    } else {
        HashSet::new()
    };
    let latest_delve_season = insts
        .iter()
        .filter(|i| i.name.to_ascii_lowercase().contains("delve"))
        .filter_map(|i| parse_season_number(&i.name))
        .max();

    for i in &insts {
        inst_name.insert(i.id, i.name.clone());
        if i.kind.contains("raid") && i.id > 0 {
            let is_world_boss = i.name.eq_ignore_ascii_case("world bosses");
            let in_active_season = if !latest_raid_encounters.is_empty() {
                i.encounters
                    .iter()
                    .any(|e| latest_raid_encounters.contains(&e.id))
            } else {
                !is_world_boss
            };
            if in_active_season && !is_world_boss {
                active_raid_ids.insert(i.id);
            }
        }
        if i.name.to_ascii_lowercase().contains("delve") {
            let in_active_delve = match latest_delve_season {
                Some(max_s) => parse_season_number(&i.name) == Some(max_s),
                None => true,
            };
            if in_active_delve {
                active_delve_ids.insert(i.id);
            }
        }
        for e in &i.encounters {
            enc_name.insert((i.id, e.id), e.name.clone());
        }
    }

    Ok(InstanceIndex {
        inst_name,
        enc_name,
        active_raid_ids,
        active_delve_ids,
    })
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

fn scan_bool_or_null(s: &mut Scanner<'_>) -> Result<bool, String> {
    s.skip_ws();
    if s.peek() == Some(b'n') {
        s.skip_value()?;
        Ok(false)
    } else {
        s.read_bool()
    }
}

fn scan_item_limit(s: &mut Scanner<'_>) -> Result<Option<ItemLimit>, String> {
    s.skip_ws();
    if s.peek() == Some(b'n') {
        s.skip_value()?;
        return Ok(None);
    }
    let mut category = 0u32;
    let mut quantity = 0u32;
    s.read_object(|key, s| match key {
        b"category" => {
            category = scan_u32_or_null(s)?;
            Ok(())
        }
        b"quantity" => {
            quantity = scan_u32_or_null(s)?;
            Ok(())
        }
        _ => s.skip_value(),
    })?;
    Ok((category > 0 && quantity > 0).then_some(ItemLimit { category, quantity }))
}

fn scan_u32_vec_or_null(s: &mut Scanner<'_>) -> Result<Vec<u32>, String> {
    s.skip_ws();
    if s.peek() == Some(b'n') {
        s.skip_value()?;
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    s.read_array(|_, s| {
        s.skip_ws();
        if s.peek() == Some(b'n') {
            s.skip_value()?;
        } else {
            out.push(s.read_u32()?);
        }
        Ok(())
    })?;
    Ok(out)
}

enum ActiveSource {
    Dungeon {
        dungeon: Option<String>,
        boss: Option<String>,
        drop_boss: String,
    },
    Raid {
        raid_name: String,
        boss: Option<String>,
    },
    Delve {
        delve_name: String,
    },
}

fn resolve_active_source(sources: &[(i64, i64)], index: &InstanceIndex) -> Option<ActiveSource> {
    for &(inst_id, enc_id) in sources {
        if inst_id == -1 {
            let dungeon = index.enc_name.get(&(-1, enc_id)).cloned();
            let boss = sources
                .iter()
                .find(|x| x.0 == enc_id)
                .and_then(|x| index.enc_name.get(&(x.0, x.1)).cloned());
            let d_label = dungeon.clone().unwrap_or_else(|| "Dungeon".into());
            let drop_boss = match &boss {
                Some(b) => format!("{d_label} / {b}"),
                None => d_label,
            };
            return Some(ActiveSource::Dungeon {
                dungeon,
                boss,
                drop_boss,
            });
        }
        if index.active_raid_ids.contains(&inst_id) {
            let raid_name = index.inst_name[&inst_id].clone();
            let boss = index.enc_name.get(&(inst_id, enc_id)).cloned();
            return Some(ActiveSource::Raid { raid_name, boss });
        }
        if index.active_delve_ids.contains(&inst_id) {
            let delve_name = index.inst_name[&inst_id].clone();
            return Some(ActiveSource::Delve { delve_name });
        }
    }
    None
}

impl RaidbotsCatalog {
    /// Parses `rb_instances.json` and `rb_equippable-items.json` from raw byte slices in one pass.
    pub fn from_bytes(inst_bytes: &[u8], equippable_bytes: &[u8]) -> Result<Self, String> {
        let index = parse_instances(inst_bytes)?;
        Self::from_index_and_equippable(index, true, None, equippable_bytes)
    }

    /// Parses `rb_equippable-items.json` even when `rb_instances.json` is missing or unparseable,
    /// preserving full `ItemMeta` (for Top Gear uniqueness / max-1 category enforcement) and item
    /// names while recording any instance-index error for Droptimizer callers.
    pub fn from_optional_instances_bytes(
        inst_bytes: Option<&[u8]>,
        equippable_bytes: &[u8],
    ) -> Result<Self, String> {
        let (index, has_instances, instances_error) = match inst_bytes {
            Some(bytes) => match parse_instances(bytes) {
                Ok(idx) => (idx, true, None),
                Err(e) => (InstanceIndex::default(), false, Some(e)),
            },
            None => (
                InstanceIndex::default(),
                false,
                Some("rb_instances.json is missing".into()),
            ),
        };
        Self::from_index_and_equippable(index, has_instances, instances_error, equippable_bytes)
    }

    fn from_index_and_equippable(
        index: InstanceIndex,
        has_instances: bool,
        instances_error: Option<String>,
        equippable_bytes: &[u8],
    ) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct Src {
            #[serde(rename = "instanceId", default)]
            instance: i64,
            #[serde(rename = "encounterId", default)]
            encounter: i64,
        }

        let cap = (equippable_bytes.len() / 460).min(131_072);
        let mut db_entries: Vec<(u32, ItemInfo)> = Vec::with_capacity(cap);
        let mut item_meta: HashMap<u32, ItemMeta> = HashMap::with_capacity(cap);
        let mut drop_items: Vec<CatalogDropItem> = Vec::new();
        let mut strictly_sorted = true;
        let mut prev_id: Option<u32> = None;

        let mut sc = Scanner::new(equippable_bytes);
        sc.read_array(|_, s| {
            let mut id: Option<u32> = None;
            let mut name: Option<String> = None;
            let mut item_class = 0u32;
            let mut item_subclass = 0u32;
            let mut inventory_type = 0u32;
            let mut has_sockets = false;
            let mut socket_info_count = 0usize;
            let mut cosmetic = false;
            let mut non_seasonal = false;
            let mut max_fixed_ilvl: Option<u32> = None;
            let mut unique_equipped = false;
            let mut item_limit: Option<ItemLimit> = None;
            let mut has_set_id = false;
            let mut stat_ids: Vec<u32> = Vec::new();
            let mut sources: Vec<(i64, i64)> = Vec::new();
            let mut specs: Vec<u32> = Vec::new();
            let mut allowable_classes: Vec<u32> = Vec::new();

            s.read_object(|key, s| match key {
                b"id" => {
                    id = Some(s.read_u32()?);
                    Ok(())
                }
                b"name" => {
                    name = Some(s.read_string()?);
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
                b"hasSockets" => {
                    has_sockets = scan_bool_or_null(s)?;
                    Ok(())
                }
                b"socketInfo" => {
                    s.skip_ws();
                    if s.peek() == Some(b'n') {
                        s.skip_value()?;
                    } else {
                        s.read_object(|k, s| match k {
                            b"sockets" => {
                                s.skip_ws();
                                if s.peek() == Some(b'n') {
                                    s.skip_value()?;
                                } else {
                                    s.read_array(|_, s| {
                                        socket_info_count += 1;
                                        s.skip_value()
                                    })?;
                                }
                                Ok(())
                            }
                            _ => s.skip_value(),
                        })?;
                    }
                    Ok(())
                }
                b"cosmetic" => {
                    cosmetic = scan_bool_or_null(s)?;
                    Ok(())
                }
                b"nonSeasonal" => {
                    non_seasonal = scan_bool_or_null(s)?;
                    Ok(())
                }
                b"fixedLevels" => {
                    s.skip_ws();
                    if s.peek() == Some(b'n') {
                        s.skip_value()?;
                    } else {
                        s.read_array(|_, s| {
                            let mut ilvl = 0u32;
                            s.read_object(|k, s| match k {
                                b"itemLevel" => {
                                    ilvl = scan_u32_or_null(s)?;
                                    Ok(())
                                }
                                _ => s.skip_value(),
                            })?;
                            if ilvl > 0 {
                                max_fixed_ilvl =
                                    Some(max_fixed_ilvl.map_or(ilvl, |cur| cur.max(ilvl)));
                            }
                            Ok(())
                        })?;
                    }
                    Ok(())
                }
                b"uniqueEquipped" => {
                    unique_equipped = scan_bool_or_null(s)?;
                    Ok(())
                }
                b"itemLimit" => {
                    item_limit = scan_item_limit(s)?;
                    Ok(())
                }
                b"itemSetId" => {
                    s.skip_ws();
                    if s.peek() == Some(b'n') {
                        s.skip_value()?;
                        has_set_id = false;
                    } else {
                        let _ = s.read_u32()?;
                        has_set_id = true;
                    }
                    Ok(())
                }
                b"stats" => {
                    s.skip_ws();
                    if s.peek() == Some(b'n') {
                        s.skip_value()?;
                    } else {
                        s.read_array(|_, s| {
                            let mut stat_id = None;
                            s.read_object(|k, s| match k {
                                b"id" => {
                                    stat_id = Some(scan_u32_or_null(s)?);
                                    Ok(())
                                }
                                _ => s.skip_value(),
                            })?;
                            if let Some(sid) = stat_id {
                                stat_ids.push(sid);
                            }
                            Ok(())
                        })?;
                    }
                    Ok(())
                }
                b"sources" => {
                    s.skip_ws();
                    if s.peek() == Some(b'n') {
                        s.skip_value()?;
                    } else {
                        let sl = s.capture_value()?;
                        let parsed_src: Vec<Src> =
                            serde_json::from_slice(sl).map_err(|e| e.to_string())?;
                        sources.extend(parsed_src.into_iter().map(|x| (x.instance, x.encounter)));
                    }
                    Ok(())
                }
                b"specs" => {
                    specs = scan_u32_vec_or_null(s)?;
                    Ok(())
                }
                b"allowableClasses" => {
                    allowable_classes = scan_u32_vec_or_null(s)?;
                    Ok(())
                }
                _ => s.skip_value(),
            })?;

            let id = id.ok_or("missing field `id`")?;
            let name = name.ok_or("missing field `name`")?;
            item_meta.insert(
                id,
                ItemMeta {
                    inventory_type,
                    item_subclass,
                    unique_equipped,
                    item_limit,
                },
            );

            let active = resolve_active_source(&sources, &index);
            let info = match &active {
                Some(ActiveSource::Dungeon { dungeon, boss, .. }) => ItemInfo {
                    name: name.clone(),
                    kind: SourceKind::Dungeon,
                    instance: dungeon.clone(),
                    boss: boss.clone(),
                },
                Some(ActiveSource::Raid { raid_name, boss }) => ItemInfo {
                    name: name.clone(),
                    kind: SourceKind::Raid,
                    instance: Some(raid_name.clone()),
                    boss: boss.clone(),
                },
                Some(ActiveSource::Delve { .. }) => ItemInfo {
                    name: name.clone(),
                    kind: SourceKind::Delves,
                    instance: Some("Delves".to_string()),
                    boss: None,
                },
                None => ItemInfo {
                    name: name.clone(),
                    kind: if has_set_id {
                        SourceKind::Tier
                    } else {
                        SourceKind::Other
                    },
                    instance: None,
                    boss: None,
                },
            };

            if let Some(prev) = prev_id
                && id <= prev
            {
                strictly_sorted = false;
            }
            prev_id = Some(id);
            db_entries.push((id, info));

            // Retain only seasonal non-cosmetic items that belong to an active drop pool.
            if !cosmetic
                && !non_seasonal
                && let Some(src) = active
                && inv_type_to_slot(inventory_type).is_some()
            {
                let (source_label, boss_label, mplus_dungeon) = match src {
                    ActiveSource::Dungeon {
                        dungeon, drop_boss, ..
                    } => (
                        "M+".to_string(),
                        drop_boss,
                        Some(dungeon.unwrap_or_else(|| "Dungeon".to_string())),
                    ),
                    ActiveSource::Raid { raid_name, boss } => {
                        (raid_name, boss.unwrap_or_default(), None)
                    }
                    ActiveSource::Delve { delve_name } => (delve_name, String::new(), None),
                };
                let socket_count = if socket_info_count > 0 {
                    socket_info_count
                } else {
                    usize::from(has_sockets)
                };
                drop_items.push(CatalogDropItem {
                    id,
                    name,
                    item_class,
                    item_subclass,
                    inventory_type,
                    socket_count,
                    max_fixed_ilvl,
                    stat_ids,
                    specs,
                    allowable_classes,
                    source: source_label,
                    boss: boss_label,
                    mplus_dungeon,
                });
            }
            Ok(())
        })?;
        sc.expect_eof()?;

        if !strictly_sorted {
            db_entries.sort_by_key(|(id, _)| *id);
            let mut deduped: Vec<(u32, ItemInfo)> = Vec::with_capacity(db_entries.len());
            for entry in db_entries {
                if let Some(last) = deduped.last_mut()
                    && last.0 == entry.0
                {
                    *last = entry;
                } else {
                    deduped.push(entry);
                }
            }
            db_entries = deduped;
        }

        Ok(Self {
            item_db: ItemDb::from_sorted_base(db_entries),
            item_meta,
            drop_items,
            has_instances,
            instances_error,
        })
    }

    /// Reads `rb_instances.json` and `rb_equippable-items.json` from `dir` in a single pass.
    pub fn from_dir(dir: &Path) -> Result<Self, String> {
        let inst_bytes = std::fs::read(dir.join("rb_instances.json"))
            .map_err(|e| format!("read rb_instances.json: {e}"))?;
        let equippable_bytes = std::fs::read(dir.join("rb_equippable-items.json"))
            .map_err(|e| format!("read rb_equippable-items.json: {e}"))?;
        Self::from_bytes(&inst_bytes, &equippable_bytes)
    }

    /// Reads `rb_equippable-items.json` strictly while treating `rb_instances.json` as optional
    /// so Top Gear item metadata remains available even if `rb_instances.json` is missing or corrupt.
    pub fn from_dir_resilient(dir: &Path) -> Result<Self, String> {
        let equippable_bytes = std::fs::read(dir.join("rb_equippable-items.json"))
            .map_err(|e| format!("read rb_equippable-items.json: {e}"))?;
        let inst_bytes = std::fs::read(dir.join("rb_instances.json")).ok();
        Self::from_optional_instances_bytes(inst_bytes.as_deref(), &equippable_bytes)
    }

    /// Returns true iff `rb_instances.json` was present and parsed cleanly.
    pub fn has_instances(&self) -> bool {
        self.has_instances
    }

    /// Returns the instance-file load/parse error, if `rb_instances.json` was missing or corrupt.
    pub fn instances_error(&self) -> Option<&str> {
        self.instances_error.as_deref()
    }

    /// O(1) reference to the shared immutable `ItemDb` projection.
    pub fn item_db(&self) -> &ItemDb {
        &self.item_db
    }

    /// O(1) lookup for an item's equip/weapon/unique/limit metadata.
    pub fn item_meta(&self, id: u32) -> Option<ItemMeta> {
        self.item_meta.get(&id).copied()
    }

    /// O(1) reference to the full `ItemMeta` table for Top Gear and Droptimizer validation.
    pub fn item_meta_map(&self) -> &HashMap<u32, ItemMeta> {
        &self.item_meta
    }

    fn item_usable_for_spec(
        it: &CatalogDropItem,
        parsed: &ParsedSimc,
        effective_spec: &str,
        spec_id: Option<u32>,
    ) -> Option<&'static str> {
        let slot = inv_type_to_slot(it.inventory_type)?;
        if !it.allowable_classes.is_empty() && !it.allowable_classes.contains(&parsed.class_id) {
            return None;
        }
        let primary_ok = spec_primary_stats(&parsed.class_token, effective_spec);
        let weapons_ok = spec_weapon_subclasses(&parsed.class_token, effective_spec);
        let any_primary: [u32; 7] = [3, 4, 5, 71, 72, 73, 74];
        let has_my_primary = it.stat_ids.iter().any(|s| primary_ok.contains(s));
        let has_any_primary = it.stat_ids.iter().any(|s| any_primary.contains(s));
        let usable = if it.inventory_type == 14 {
            spec_uses_shield(&parsed.class_token, effective_spec)
                && (has_my_primary || !has_any_primary)
        } else if it.inventory_type == 23 {
            spec_uses_caster_offhand(&parsed.class_token, effective_spec)
                && (has_my_primary || !has_any_primary)
        } else if it.inventory_type == 22 {
            it.item_class == 2
                && spec_dual_wields(&parsed.class_token, effective_spec)
                && weapons_ok.contains(&it.item_subclass)
                && (has_my_primary || !has_any_primary)
        } else if it.item_class == 2 {
            weapons_ok.contains(&it.item_subclass) && (has_my_primary || !has_any_primary)
        } else if slot == "trinket" {
            if let (Some(sid), false) = (spec_id, it.specs.is_empty()) {
                it.specs.contains(&sid)
            } else {
                has_my_primary || !has_any_primary
            }
        } else if matches!(slot, "neck" | "finger" | "back") {
            !has_any_primary || has_my_primary
        } else {
            it.item_class == 4
                && it.item_subclass == parsed.armor_subclass
                && (has_my_primary || !has_any_primary)
        };
        usable.then_some(slot)
    }

    fn resolve_effective_spec<'a>(
        parsed: &'a ParsedSimc,
        effective_spec: &'a str,
    ) -> (&'a str, Option<u32>) {
        let spec_tok = if effective_spec.trim().is_empty() {
            parsed.spec.as_str()
        } else {
            effective_spec.trim()
        };
        let spec_id = crate::wow::lookup_spec(&parsed.class_token, spec_tok)
            .map(|s| s.spec_id)
            .or_else(|| crate::wow::spec_id(&parsed.full_spec_display()));
        (spec_tok, spec_id)
    }

    /// Projects the current-season M+ / Raid / Delve Droptimizer candidate pool and equipped
    /// `main_hand` metadata for `parsed` under `effective_spec` without touching the filesystem.
    pub fn droptimizer_pool_for_spec(
        &self,
        parsed: &ParsedSimc,
        effective_spec: &str,
    ) -> DroptimizerPool {
        let (spec_tok, spec_id) = Self::resolve_effective_spec(parsed, effective_spec);
        let equipped_mh_id = parsed
            .equipped_items
            .iter()
            .find(|it| it.slot == "main_hand")
            .map(|it| it.id);
        let equipped_main_hand = equipped_mh_id
            .and_then(|id| self.item_meta.get(&id))
            .map(|m| (m.inventory_type, m.item_subclass));

        let mut candidates = Vec::new();
        for it in &self.drop_items {
            let Some(slot) = Self::item_usable_for_spec(it, parsed, spec_tok, spec_id) else {
                continue;
            };
            candidates.push(DropCandidate {
                id: it.id,
                name: it.name.clone(),
                slot: slot.to_string(),
                inventory_type: it.inventory_type,
                item_subclass: it.item_subclass,
                socket_count: it.socket_count,
                max_fixed_ilvl: it.max_fixed_ilvl,
                source: it.source.clone(),
                boss: it.boss.clone(),
            });
        }

        DroptimizerPool {
            candidates,
            equipped_main_hand,
        }
    }

    /// Projects the current-season M+ / Raid / Delve Droptimizer candidate pool and equipped
    /// `main_hand` metadata for `parsed` (preferring `parsed.loot_spec` when present, else `parsed.spec`).
    pub fn droptimizer_pool(&self, parsed: &ParsedSimc) -> DroptimizerPool {
        let effective = parsed.loot_spec.as_deref().unwrap_or(&parsed.spec);
        self.droptimizer_pool_for_spec(parsed, effective)
    }

    /// Returns deduplicated eligible `item_id` sets per active M+ dungeon (`inst_id == -1`)
    /// matching `droptimizer_pool_for_spec` eligibility for `(parsed, effective_spec)`.
    pub fn mplus_dungeon_pools(
        &self,
        parsed: &ParsedSimc,
        effective_spec: &str,
    ) -> BTreeMap<String, BTreeSet<u32>> {
        let (spec_tok, spec_id) = Self::resolve_effective_spec(parsed, effective_spec);
        let mut pools: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
        for it in &self.drop_items {
            let Some(dungeon) = it.mplus_dungeon.as_deref() else {
                continue;
            };
            if Self::item_usable_for_spec(it, parsed, spec_tok, spec_id).is_some() {
                pools.entry(dungeon.to_string()).or_default().insert(it.id);
            }
        }
        pools
    }

    /// Convenience projection returning only the filtered Droptimizer candidate list.
    pub fn droptimizer_candidates(&self, parsed: &ParsedSimc) -> Vec<DropCandidate> {
        self.droptimizer_pool(parsed).candidates
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{SimType, generate_simc_input_with_meta};
    use crate::simc_profile::parse_simc_text;

    fn generate_droptimizer(
        catalog: &RaidbotsCatalog,
        parsed: &ParsedSimc,
        drop_ilvl: Option<u32>,
    ) -> crate::protocol::GeneratedSimInput {
        let pool = catalog.droptimizer_pool(parsed);
        generate_simc_input_with_meta(
            parsed,
            SimType::Droptimizer,
            drop_ilvl,
            catalog.item_meta_map(),
            Some(&pool),
        )
        .unwrap()
    }

    #[test]
    fn single_parse_serves_item_db_item_meta_and_droptimizer_consistently() {
        let insts = br#"[
            {"id":-91,"name":"Season 1 Raids","type":"raid","encounters":[{"id":2733,"name":"S1 Boss"}]},
            {"id":-102,"name":"Season 2 Raids","type":"raid","encounters":[{"id":2888,"name":"S2 Boss"}]},
            {"id":1307,"name":"The Voidspire","type":"raid","encounters":[{"id":2733,"name":"S1 Boss"}]},
            {"id":1312,"name":"World Bosses","type":"raid","encounters":[{"id":2827,"name":"World Boss"}]},
            {"id":1320,"name":"The Venomous Abyss","type":"raid","encounters":[{"id":2888,"name":"S2 Boss"}]},
            {"id":-92,"name":"Delves Season 1","type":"delve-mid1","encounters":[{"id":-92,"name":"Delves Season 1"}]},
            {"id":-98,"name":"Delves Season 2","type":"delve-mid2","encounters":[{"id":-98,"name":"Delves Season 2"}]}
        ]"#;
        let items = br#"[
            {"id":820001,"name":"S1 Raid Ring","itemClass":4,"itemSubClass":0,"inventoryType":11,"stats":[{"id":32}],"sources":[{"instanceId":1307,"encounterId":2733}]},
            {"id":820002,"name":"World Boss Ring","itemClass":4,"itemSubClass":0,"inventoryType":11,"stats":[{"id":32}],"sources":[{"instanceId":1312,"encounterId":2827}]},
            {"id":820003,"name":"S2 Raid Ring","itemClass":4,"itemSubClass":0,"inventoryType":11,"uniqueEquipped":true,"itemLimit":{"category":512,"quantity":2},"stats":[{"id":32}],"sources":[{"instanceId":1320,"encounterId":2888}]},
            {"id":820004,"name":"S1 Delve Ring","itemClass":4,"itemSubClass":0,"inventoryType":11,"stats":[{"id":32}],"sources":[{"instanceId":-92,"encounterId":-92}]},
            {"id":820005,"name":"S2 Delve Ring","itemClass":4,"itemSubClass":0,"inventoryType":11,"stats":[{"id":32}],"sources":[{"instanceId":-98,"encounterId":-98}]}
        ]"#;

        let catalog = RaidbotsCatalog::from_bytes(insts, items).unwrap();

        // 1. ItemDb projection applies the exact same active-season + World Boss exclusion!
        assert_eq!(
            catalog.item_db().get(820001).unwrap().kind,
            SourceKind::Other
        );
        assert_eq!(
            catalog.item_db().get(820002).unwrap().kind,
            SourceKind::Other
        );
        assert_eq!(
            catalog.item_db().get(820003).unwrap().kind,
            SourceKind::Raid
        );
        assert_eq!(
            catalog.item_db().get(820003).unwrap().instance.as_deref(),
            Some("The Venomous Abyss")
        );
        assert_eq!(
            catalog.item_db().get(820004).unwrap().kind,
            SourceKind::Other
        );
        assert_eq!(
            catalog.item_db().get(820005).unwrap().kind,
            SourceKind::Delves
        );

        // 2. ItemMeta projection is populated in the exact same scan.
        let meta = catalog.item_meta(820003).unwrap();
        assert_eq!(meta.inventory_type, 11);
        assert!(meta.unique_equipped);
        assert_eq!(
            meta.item_limit,
            Some(ItemLimit {
                category: 512,
                quantity: 2
            })
        );

        // 3. Droptimizer projection matches ItemDb seasonal scope identically.
        let rogue = parse_simc_text(
            "rogue=\"Nemreaper\"\nlevel=90\nspec=subtlety\nhead=,id=10,ilevel=330\n",
        )
        .unwrap();
        let dr = generate_droptimizer(&catalog, &rogue, Some(334));
        assert!(dr.simc_body.contains("id=820003"));
        assert!(dr.simc_body.contains("id=820005"));
        assert!(!dr.simc_body.contains("id=820001"));
        assert!(!dr.simc_body.contains("id=820002"));
        assert!(!dr.simc_body.contains("id=820004"));
    }

    #[test]
    fn s6_devourer_demon_hunter_droptimizer_filter_uses_intellect_not_agility() {
        let parsed = parse_simc_text(
            "demonhunter=\"Voidblade\"\nlevel=90\nspec=devourer\nhead=,id=100,ilevel=330\n",
        )
        .unwrap();
        let catalog = RaidbotsCatalog::from_bytes(
            br#"[{"id":2001,"name":"Test Raid","type":"raid","encounters":[{"id":3001,"name":"Boss"}]}]"#,
            br#"[
                {"id":400001,"name":"Void Int Trinket","itemClass":4,"itemSubClass":0,"inventoryType":12,"specs":[1480],"stats":[{"id":5}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":400002,"name":"Agi Only Trinket","itemClass":4,"itemSubClass":0,"inventoryType":12,"specs":[577],"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":400003,"name":"Int Leather Helm","itemClass":4,"itemSubClass":2,"inventoryType":1,"stats":[{"id":5}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":400004,"name":"Agi Only Leather Helm","itemClass":4,"itemSubClass":2,"inventoryType":1,"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]}
            ]"#,
        )
        .unwrap();
        let dr = generate_droptimizer(&catalog, &parsed, Some(334));
        assert!(dr.simc_body.contains("id=400001"));
        assert!(!dr.simc_body.contains("id=400002"));
        assert!(dr.simc_body.contains("id=400003"));
        assert!(!dr.simc_body.contains("id=400004"));
    }

    #[test]
    fn s7_droptimizer_handles_shields_caster_offhands_dual_wield_and_2h_offhand_clear() {
        let catalog = RaidbotsCatalog::from_bytes(
            br#"[{"id":2001,"name":"Test Raid","type":"raid","encounters":[{"id":3001,"name":"Boss"}]}]"#,
            br#"[
                {"id":500001,"name":"Aegis Shield","itemClass":4,"itemSubClass":6,"inventoryType":14,"stats":[{"id":4},{"id":5}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":500002,"name":"Arcane Tome","itemClass":4,"itemSubClass":0,"inventoryType":23,"stats":[{"id":5}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":500003,"name":"Shadow Dagger","itemClass":2,"itemSubClass":15,"inventoryType":13,"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":500004,"name":"Offhand Fang","itemClass":2,"itemSubClass":15,"inventoryType":22,"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":500005,"name":"Great Staff","itemClass":2,"itemSubClass":10,"inventoryType":17,"stats":[{"id":5}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":500006,"name":"Titan Greatsword","itemClass":2,"itemSubClass":8,"inventoryType":17,"stats":[{"id":4}],"sources":[{"instanceId":2001,"encounterId":3001}]}
            ]"#,
        )
        .unwrap();

        let prot = parse_simc_text(
            "warrior=\"Tank\"\nlevel=90\nspec=protection\nmain_hand=,id=10,ilevel=330\noff_hand=,id=11,ilevel=330\n",
        )
        .unwrap();
        let dr_prot = generate_droptimizer(&catalog, &prot, Some(334));
        assert!(
            dr_prot
                .simc_body
                .contains("+=off_hand=,id=500001,ilevel=334")
        );
        assert!(!dr_prot.simc_body.contains("id=500002"));

        let mage = parse_simc_text(
            "mage=\"Wiz\"\nlevel=90\nspec=arcane\nmain_hand=,id=20,ilevel=330\noff_hand=,id=21,ilevel=330\n",
        )
        .unwrap();
        let dr_mage = generate_droptimizer(&catalog, &mage, Some(334));
        assert!(
            dr_mage
                .simc_body
                .contains("+=off_hand=,id=500002,ilevel=334")
        );
        assert!(!dr_mage.simc_body.contains("id=500001"));
        assert!(
            dr_mage
                .simc_body
                .contains("+=main_hand=,id=500005,ilevel=334\n")
        );
        assert!(
            dr_mage
                .simc_body
                .contains("profileset.\"drop_main_hand_500005_Great_Staff\"+=off_hand=empty\n")
        );

        let rogue = parse_simc_text(
            "rogue=\"Stab\"\nlevel=90\nspec=subtlety\nmain_hand=,id=30,ilevel=330\noff_hand=,id=31,ilevel=330\n",
        )
        .unwrap();
        let dr_rogue = generate_droptimizer(&catalog, &rogue, Some(334));
        assert!(
            dr_rogue
                .simc_body
                .contains("+=main_hand=,id=500003,ilevel=334")
        );
        assert!(
            dr_rogue
                .simc_body
                .contains("+=off_hand=,id=500003,ilevel=334")
        );
        assert!(
            dr_rogue
                .simc_body
                .contains("+=off_hand=,id=500004,ilevel=334")
        );
        assert!(!dr_rogue.simc_body.contains("+=main_hand=,id=500004"));

        let arms = parse_simc_text(
            "warrior=\"ArmsGuy\"\nlevel=90\nspec=arms\nmain_hand=,id=40,ilevel=330\n",
        )
        .unwrap();
        let dr_arms = generate_droptimizer(&catalog, &arms, Some(334));
        assert!(
            dr_arms
                .simc_body
                .contains("+=main_hand=,id=500006,ilevel=334\n")
        );
        assert!(
            dr_arms.simc_body.contains(
                "profileset.\"drop_main_hand_500006_Titan_Greatsword\"+=off_hand=empty\n"
            )
        );
        assert!(!dr_arms.simc_body.contains("+=off_hand=,id=500006"));

        let fury = parse_simc_text(
            "warrior=\"FuryGuy\"\nlevel=90\nspec=fury\nmain_hand=,id=40,ilevel=330\noff_hand=,id=41,ilevel=330\n",
        )
        .unwrap();
        let dr_fury = generate_droptimizer(&catalog, &fury, Some(334));
        assert!(
            dr_fury
                .simc_body
                .contains("+=main_hand=,id=500006,ilevel=334\n")
        );
        assert!(
            dr_fury
                .simc_body
                .contains("+=off_hand=,id=500006,ilevel=334\n")
        );
        assert!(!dr_fury.simc_body.contains("off_hand=empty"));
    }

    #[test]
    fn s7_f1_skips_offhand_candidates_when_2h_equipped_and_keeps_1h_oh_and_fury() {
        let catalog = RaidbotsCatalog::from_bytes(
            br#"[{"id":2001,"name":"Test Raid","type":"raid","encounters":[{"id":3001,"name":"Boss"}]}]"#,
            br#"[
                {"id":251191,"name":"Luminescent Sprout","itemClass":4,"itemSubClass":0,"inventoryType":23,"stats":[{"id":5}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":600001,"name":"Aegis Shield","itemClass":4,"itemSubClass":6,"inventoryType":14,"stats":[{"id":4},{"id":5}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":600002,"name":"Frost Staff","itemClass":2,"itemSubClass":10,"inventoryType":17,"stats":[{"id":5}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":600003,"name":"Old Crafted Staff","itemClass":2,"itemSubClass":10,"inventoryType":17,"stats":[{"id":5}],"sources":[]},
                {"id":600004,"name":"Agi Polearm","itemClass":2,"itemSubClass":6,"inventoryType":17,"stats":[{"id":3}],"sources":[]},
                {"id":600005,"name":"Agi 1H Sword","itemClass":2,"itemSubClass":7,"inventoryType":13,"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":600006,"name":"Str 2H Greatsword","itemClass":2,"itemSubClass":8,"inventoryType":17,"stats":[{"id":4}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":600007,"name":"Str 1H Sword","itemClass":2,"itemSubClass":7,"inventoryType":13,"stats":[{"id":4}],"sources":[{"instanceId":2001,"encounterId":3001}]}
            ]"#,
        )
        .unwrap();

        let staff_mage = parse_simc_text(
            "mage=\"Frosty\"\nlevel=90\nspec=frost\nmain_hand=,id=600003,ilevel=330\n",
        )
        .unwrap();
        let dr_mage = generate_droptimizer(&catalog, &staff_mage, Some(334));
        assert!(!dr_mage.simc_body.contains("+=off_hand=,id=251191"));
        assert!(
            dr_mage
                .simc_body
                .contains("+=main_hand=,id=600002,ilevel=334\n")
        );

        let ww_2h = parse_simc_text(
            "monk=\"Punchy\"\nlevel=90\nspec=windwalker\nmain_hand=,id=600004,ilevel=330\n",
        )
        .unwrap();
        let dr_ww = generate_droptimizer(&catalog, &ww_2h, Some(334));
        assert!(
            !dr_ww.simc_body.contains("+=off_hand=,id=")
                && !dr_ww.meta.iter().any(|m| m.slot == "off_hand")
        );
        assert!(
            dr_ww
                .simc_body
                .contains("+=main_hand=,id=600005,ilevel=334")
        );

        let dk_2h = parse_simc_text(
            "deathknight=\"Arthas\"\nlevel=90\nspec=frost\nmain_hand=,id=600006,ilevel=330\n",
        )
        .unwrap();
        let dr_dk = generate_droptimizer(&catalog, &dk_2h, Some(334));
        assert!(
            !dr_dk.simc_body.contains("+=off_hand=,id=")
                && !dr_dk.meta.iter().any(|m| m.slot == "off_hand")
        );
        assert!(
            dr_dk
                .simc_body
                .contains("+=main_hand=,id=600007,ilevel=334")
        );
        assert!(
            dr_dk
                .simc_body
                .contains("+=main_hand=,id=600006,ilevel=334")
        );

        let unknown_mh_mage = parse_simc_text(
            "mage=\"Crafted\"\nlevel=90\nspec=frost\nmain_hand=,id=999999,ilevel=330\n",
        )
        .unwrap();
        let dr_unk = generate_droptimizer(&catalog, &unknown_mh_mage, Some(334));
        assert!(
            !dr_unk.simc_body.contains("+=off_hand=,id=")
                && !dr_unk.meta.iter().any(|m| m.slot == "off_hand")
        );

        let dk_dw = parse_simc_text(
            "deathknight=\"DualDK\"\nlevel=90\nspec=frost\nmain_hand=,id=999997,ilevel=330\noff_hand=,id=999996,ilevel=330\n",
        )
        .unwrap();
        let dr_dk_dw = generate_droptimizer(&catalog, &dk_dw, Some(334));
        assert!(
            dr_dk_dw
                .simc_body
                .contains("+=main_hand=,id=600007,ilevel=334")
        );
        assert!(
            dr_dk_dw
                .simc_body
                .contains("+=off_hand=,id=600007,ilevel=334")
        );

        let dk_confirmed_1h = parse_simc_text(
            "deathknight=\"OneHandDK\"\nlevel=90\nspec=frost\nmain_hand=,id=600007,ilevel=330\n",
        )
        .unwrap();
        let dr_dk_1h = generate_droptimizer(&catalog, &dk_confirmed_1h, Some(334));
        assert!(
            dr_dk_1h
                .simc_body
                .contains("+=off_hand=,id=600007,ilevel=334")
        );

        let caster_1h_oh = parse_simc_text(
            "mage=\"WandMage\"\nlevel=90\nspec=frost\nmain_hand=,id=999995,ilevel=330\noff_hand=,id=999994,ilevel=330\n",
        )
        .unwrap();
        let dr_caster_oh = generate_droptimizer(&catalog, &caster_1h_oh, Some(334));
        assert!(
            dr_caster_oh
                .simc_body
                .contains("+=off_hand=,id=251191,ilevel=334")
        );

        let prot = parse_simc_text(
            "warrior=\"Tank\"\nlevel=90\nspec=protection\nmain_hand=,id=999993,ilevel=330\noff_hand=,id=999992,ilevel=330\n",
        )
        .unwrap();
        let dr_prot = generate_droptimizer(&catalog, &prot, Some(334));
        assert!(
            dr_prot
                .simc_body
                .contains("+=off_hand=,id=600001,ilevel=334")
        );

        let fury_2h_no_oh = parse_simc_text(
            "warrior=\"Fury\"\nlevel=90\nspec=fury\nmain_hand=,id=600006,ilevel=330\n",
        )
        .unwrap();
        let dr_fury = generate_droptimizer(&catalog, &fury_2h_no_oh, Some(334));
        assert!(
            dr_fury
                .simc_body
                .contains("+=main_hand=,id=600006,ilevel=334")
        );
        assert!(
            dr_fury
                .simc_body
                .contains("+=off_hand=,id=600006,ilevel=334")
        );
        assert!(!dr_fury.simc_body.contains("off_hand=empty"));
    }

    #[test]
    fn sim6_sim7_sim8_sim9_sim10_weapon_cosmetic_nonseasonal_and_outlaw_filters() {
        let catalog = RaidbotsCatalog::from_bytes(
            br#"[{"id":2001,"name":"Test Raid","type":"raid","encounters":[{"id":3001,"name":"Boss"}]}]"#,
            br#"[
                {"id":268213,"name":"Surv 2H Axe","itemClass":2,"itemSubClass":1,"inventoryType":17,"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":810001,"name":"Surv 2H Sword","itemClass":2,"itemSubClass":8,"inventoryType":17,"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":810002,"name":"Surv 1H Axe","itemClass":2,"itemSubClass":0,"inventoryType":13,"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":810003,"name":"Surv 1H Sword","itemClass":2,"itemSubClass":7,"inventoryType":13,"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":810004,"name":"Agi Dagger","itemClass":2,"itemSubClass":15,"inventoryType":13,"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":810005,"name":"Agi Fist","itemClass":2,"itemSubClass":13,"inventoryType":13,"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":810006,"name":"Agi 1H Mace","itemClass":2,"itemSubClass":4,"inventoryType":13,"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":810007,"name":"Agi Bow","itemClass":2,"itemSubClass":2,"inventoryType":15,"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":271092,"name":"Jan'thrazet, the Soul Fang","itemClass":2,"itemSubClass":15,"inventoryType":13,"stats":[{"id":5}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":258045,"name":"Dawnblade's Glaives","itemClass":2,"itemSubClass":9,"inventoryType":13,"cosmetic":true,"stats":[],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":268282,"name":"Luxurious Loamstriders","itemClass":4,"itemSubClass":2,"inventoryType":8,"nonSeasonal":true,"fixedLevels":[{"itemLevel":259},{"itemLevel":298}],"stats":[{"id":3},{"id":5}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":810008,"name":"Fixed Cap Boots","itemClass":4,"itemSubClass":2,"inventoryType":8,"nonSeasonal":false,"fixedLevels":[{"itemLevel":272},{"itemLevel":298}],"stats":[{"id":3},{"id":5}],"sources":[{"instanceId":2001,"encounterId":3001}]}
            ]"#,
        )
        .unwrap();

        let surv = parse_simc_text(
            "hunter=\"Rexxar\"\nlevel=90\nspec=survival\nmain_hand=,id=810002,ilevel=320\noff_hand=,id=810003,ilevel=320\n",
        )
        .unwrap();
        let dr_surv = generate_droptimizer(&catalog, &surv, Some(334));
        for want in [
            "id=268213",
            "id=810001",
            "id=810002",
            "id=810003",
            "id=810004",
        ] {
            assert!(dr_surv.simc_body.contains(want));
        }
        assert!(
            dr_surv
                .simc_body
                .contains("+=off_hand=,id=810004,ilevel=334")
        );
        for banned in ["id=810005", "id=810006", "id=810007"] {
            assert!(!dr_surv.simc_body.contains(banned));
        }

        let dev = parse_simc_text(
            "demonhunter=\"Devour\"\nlevel=90\nspec=devourer\nmain_hand=,id=10,ilevel=320\noff_hand=,id=11,ilevel=320\n",
        )
        .unwrap();
        let dr_dev = generate_droptimizer(&catalog, &dev, Some(334));
        assert!(
            dr_dev
                .simc_body
                .contains("+=main_hand=,id=271092,ilevel=334")
        );
        assert!(
            dr_dev
                .simc_body
                .contains("+=off_hand=,id=271092,ilevel=334")
        );
        assert!(!dr_dev.simc_body.contains("id=258045"));
        assert!(!dr_dev.simc_body.contains("id=268282"));
        assert!(dr_dev.simc_body.contains("+=feet=,id=810008,ilevel=298"));

        let havoc = parse_simc_text(
            "demonhunter=\"Illidan\"\nlevel=90\nspec=havoc\nmain_hand=,id=10,ilevel=320\noff_hand=,id=11,ilevel=320\n",
        )
        .unwrap();
        let dr_hav = generate_droptimizer(&catalog, &havoc, Some(334));
        assert!(!dr_hav.simc_body.contains("id=810004"));
        assert!(!dr_hav.simc_body.contains("id=258045"));

        let outlaw = parse_simc_text(
            "rogue=\"Pirate\"\nlevel=90\nspec=outlaw\nmain_hand=,id=810003,ilevel=320\noff_hand=,id=810004,ilevel=320\n",
        )
        .unwrap();
        let dr_out = generate_droptimizer(&catalog, &outlaw, Some(334));
        assert!(!dr_out.simc_body.contains("+=main_hand=,id=810004"));
        assert!(
            dr_out
                .simc_body
                .contains("+=off_hand=,id=810004,ilevel=334")
        );
        assert!(
            dr_out
                .simc_body
                .contains("+=main_hand=,id=810003,ilevel=334")
        );

        // Exercise `droptimizer_candidates` convenience accessor directly.
        assert!(!catalog.droptimizer_candidates(&outlaw).is_empty());
    }

    #[test]
    fn mplus_dungeon_pools_deduplicates_eligible_items_and_respects_effective_spec() {
        let insts = br#"[
            {"id":-1,"name":"Mythic+ Dungeons","type":"mplus-chest","encounters":[
                {"id":1030,"name":"Temple of Sethraliss"},
                {"id":1304,"name":"Murder Row"}
            ]},
            {"id":1320,"name":"The Venomous Abyss","type":"raid","encounters":[{"id":2888,"name":"S2 Boss"}]}
        ]"#;
        let items = br#"[
            {"id":500001,"name":"Temple Dagger","itemClass":2,"itemSubClass":15,"inventoryType":13,"stats":[{"id":3}],"sources":[{"instanceId":-1,"encounterId":1030}]},
            {"id":500002,"name":"Temple 1H Sword","itemClass":2,"itemSubClass":7,"inventoryType":13,"stats":[{"id":3}],"sources":[{"instanceId":-1,"encounterId":1030}]},
            {"id":500003,"name":"Temple Ring","itemClass":4,"itemSubClass":0,"inventoryType":11,"stats":[{"id":32}],"sources":[{"instanceId":-1,"encounterId":1030}]},
            {"id":500004,"name":"Row Outlaw Trinket","itemClass":4,"itemSubClass":0,"inventoryType":12,"specs":[260],"stats":[{"id":3}],"sources":[{"instanceId":-1,"encounterId":1304}]},
            {"id":500005,"name":"Row Sub Trinket","itemClass":4,"itemSubClass":0,"inventoryType":12,"specs":[261],"stats":[{"id":3}],"sources":[{"instanceId":-1,"encounterId":1304}]},
            {"id":500006,"name":"Raid Ring","itemClass":4,"itemSubClass":0,"inventoryType":11,"stats":[{"id":32}],"sources":[{"instanceId":1320,"encounterId":2888}]}
        ]"#;

        let catalog = RaidbotsCatalog::from_bytes(insts, items).unwrap();
        let sub_rogue = parse_simc_text(
            "rogue=\"Nemreaper\"\nlevel=90\nspec=subtlety\nhead=,id=10,ilevel=330\n",
        )
        .unwrap();

        let sub_pools = catalog.mplus_dungeon_pools(&sub_rogue, "subtlety");
        assert_eq!(
            sub_pools["Temple of Sethraliss"],
            BTreeSet::from([500001, 500003]),
            "Subtlety gets dagger + ring, not 1H sword"
        );
        assert_eq!(
            sub_pools["Murder Row"],
            BTreeSet::from([500005]),
            "Subtlety gets Sub trinket only; raid items excluded"
        );
        assert!(!sub_pools.contains_key("The Venomous Abyss"));

        let outlaw_pools = catalog.mplus_dungeon_pools(&sub_rogue, "outlaw");
        assert_eq!(
            outlaw_pools["Temple of Sethraliss"],
            BTreeSet::from([500001, 500002, 500003]),
            "Outlaw loot-spec override includes 1H sword alongside dagger + ring"
        );
        assert_eq!(
            outlaw_pools["Murder Row"],
            BTreeSet::from([500004]),
            "Outlaw loot-spec override switches to Outlaw trinket"
        );

        // droptimizer_pool_for_spec aligns 1:1 with mplus_dungeon_pools for the same effective spec.
        let outlaw_drop_ids: BTreeSet<u32> = catalog
            .droptimizer_pool_for_spec(&sub_rogue, "outlaw")
            .candidates
            .into_iter()
            .filter(|c| c.source == "M+")
            .map(|c| c.id)
            .collect();
        let pooled_ids: BTreeSet<u32> = outlaw_pools
            .values()
            .flat_map(|s| s.iter().copied())
            .collect();
        assert_eq!(outlaw_drop_ids, pooled_ids);
    }
}
