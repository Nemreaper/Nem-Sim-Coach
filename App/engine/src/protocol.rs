//! Pure SimulationCraft protocol generator: Top Gear Pass 1 & Pass 2, Droptimizer profilesets,
//! Quick Sim / Stat Weights inputs, JSON2 profileset merging, stage normalization, and CLI args.
//!
//! Accepts item metadata and Droptimizer candidate pools as plain caller-supplied values with zero
//! UI or filesystem dependencies.
use crate::simc_input;
use crate::simc_json::{Stage, Tag};
use crate::simc_profile::{
    BagItem, ItemMeta, ParsedSimc, ValidatedItem, WeaponHandedness, allow_droptimizer_off_hand,
    classify_bag_weapon, is_two_handed_weapon, join_u32, loadout_violates_constraints, paired_slot,
    socketable_slot_cap, spec_dual_wields,
};
use crate::weekly_plan::{SkippedVaultChoice, UpgradeCatalog};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Droptimizer upgrade track presets (Midnight Season 2 item levels) + Custom ilvl.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DropTrack {
    Veteran,
    Champion,
    Hero,
    #[default]
    Myth,
    Custom,
}

impl DropTrack {
    pub const PRESETS: [DropTrack; 4] = [
        DropTrack::Veteran,
        DropTrack::Champion,
        DropTrack::Hero,
        DropTrack::Myth,
    ];

    pub fn label(self) -> &'static str {
        match self {
            DropTrack::Veteran => "Veteran",
            DropTrack::Champion => "Champion",
            DropTrack::Hero => "Hero",
            DropTrack::Myth => "Myth",
            DropTrack::Custom => "Custom",
        }
    }

    pub fn default_ilvl(self) -> u32 {
        match self {
            DropTrack::Veteran => 295,
            DropTrack::Champion => 308,
            DropTrack::Hero => 321,
            DropTrack::Myth => 334,
            DropTrack::Custom => 334,
        }
    }

    pub fn from_ilvl(ilvl: u32) -> Self {
        for p in Self::PRESETS {
            if p.default_ilvl() == ilvl {
                return p;
            }
        }
        DropTrack::Custom
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SimType {
    TopGear,
    Droptimizer,
    QuickSim,
    StatWeights,
}

impl SimType {
    pub const ALL: [SimType; 4] = [
        SimType::TopGear,
        SimType::Droptimizer,
        SimType::QuickSim,
        SimType::StatWeights,
    ];
    pub fn label(self) -> &'static str {
        match self {
            SimType::TopGear => "Top Gear",
            SimType::Droptimizer => "Droptimizer",
            SimType::QuickSim => "Quick Sim",
            SimType::StatWeights => "Stat Weights",
        }
    }
    pub fn slug(self) -> &'static str {
        match self {
            SimType::TopGear => "topgear",
            SimType::Droptimizer => "droptimizer",
            SimType::QuickSim => "quick",
            SimType::StatWeights => "weights",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GeneratedMetaEntry {
    pub name: String,
    #[serde(default)]
    pub slot: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub id: u32,
    #[serde(default)]
    pub item: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub boss: String,
    #[serde(default)]
    pub owned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ilvl: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct GeneratedSimInput {
    pub simc_body: String,
    pub meta: Vec<GeneratedMetaEntry>,
    pub profileset_count: usize,
}

/// One filtered Droptimizer candidate supplied by the catalog/caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DropCandidate {
    pub id: u32,
    pub name: String,
    pub slot: String,
    pub inventory_type: u32,
    pub item_subclass: u32,
    pub socket_count: usize,
    pub max_fixed_ilvl: Option<u32>,
    pub source: String,
    pub boss: String,
}

/// Caller-supplied Droptimizer candidate pool and equipped `main_hand` metadata.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DroptimizerPool {
    pub candidates: Vec<DropCandidate>,
    pub equipped_main_hand: Option<(u32, u32)>,
}

/// Generated Great Vault simulation input, including every Vault choice skipped for missing
/// metadata or equip legality violations (`WP-F6`, `DN1`).
#[derive(Clone, Debug)]
pub struct GeneratedVaultSimInput {
    pub simc_body: String,
    pub meta: Vec<GeneratedMetaEntry>,
    pub profileset_count: usize,
    pub skipped_choices: Vec<SkippedVaultChoice>,
}

/// Metadata for one bounded (`<= 16`) `+1`-rank Crest Upgrade profileset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrestCandidateMeta {
    pub profileset_name: String,
    pub slot: String,
    pub item_id: u32,
    pub label: String,
    pub from_full_name: String,
    pub to_full_name: String,
    pub from_ilvl: Option<u32>,
    pub to_ilvl: Option<u32>,
    pub currency_id: u32,
    pub currency_name: String,
    pub cost: u32,
}

/// Generated Crest Upgrade simulation input (bounded to at most 16 combat slots).
#[derive(Clone, Debug)]
pub struct GeneratedCrestSimInput {
    pub simc_body: String,
    pub candidates: Vec<CrestCandidateMeta>,
    pub profileset_count: usize,
}

/// Builds Top Gear-legal Great Vault single-choice profilesets (`WP-F6`, `DN1`).
///
/// - Fails closed when `ItemMeta` is uncached/missing for a Vault item by recording it in
///   `skipped_choices` rather than emitting an unverified profileset.
/// - Enforces full Top Gear equip legality (`loadout_violates_constraints`, weapon hand rules,
///   2H+OH prevention, unique-equipped rings/trinkets/weapons, `itemLimit`, embellishment cap).
/// - Records EVERY choice rejected in all candidate slots into `skipped_choices` so callers
///   suppress `TakeTokens` whenever any choice was skipped instead of simmed.
pub fn generate_vault_sim_input(
    parsed: &ParsedSimc,
    vault_items: &[BagItem],
    item_meta: &HashMap<u32, ItemMeta>,
) -> GeneratedVaultSimInput {
    let mut body = parsed.render_simc();
    body.push_str("\n# Nem Sim Coach — Great Vault Choices\n");
    let mut meta = Vec::new();
    let mut profileset_count = 0usize;
    let mut skipped_choices = Vec::new();

    let equipped_by_slot: HashMap<&str, &ValidatedItem> = parsed
        .equipped_items
        .iter()
        .map(|it| (it.slot.as_str(), it))
        .collect();
    let base_loadout: HashMap<&str, (u32, bool)> = parsed
        .equipped_items
        .iter()
        .map(|it| (it.slot.as_str(), (it.id, it.has_active_embellishment())))
        .collect();

    let is_fury = parsed.class_token == "warrior" && parsed.spec == "fury";
    let dual_wield = spec_dual_wields(&parsed.class_token, &parsed.spec);
    let equipped_mh_meta = equipped_by_slot
        .get("main_hand")
        .and_then(|eq| item_meta.get(&eq.id))
        .map(|m| (m.inventory_type, m.item_subclass));
    let allow_off_hand = allow_droptimizer_off_hand(
        &parsed.class_token,
        &parsed.spec,
        equipped_by_slot.contains_key("main_hand"),
        equipped_by_slot.contains_key("off_hand"),
        equipped_mh_meta,
    );

    let mut seen_raw: HashSet<(String, String)> = HashSet::new();
    for (idx, choice) in vault_items.iter().enumerate() {
        let choice_name = choice
            .name
            .clone()
            .unwrap_or_else(|| format!("Item {}", choice.item.id));
        if !simc_input::is_slot(&choice.item.slot) {
            skipped_choices.push(SkippedVaultChoice {
                name: choice_name,
                slot: choice.item.slot.clone(),
                item_id: choice.item.id,
                reason: format!("Unsupported equip slot '{}'", choice.item.slot),
            });
            continue;
        }

        // Fail closed when required ItemMeta is missing (WP-F6).
        let Some(choice_meta) = item_meta.get(&choice.item.id) else {
            skipped_choices.push(SkippedVaultChoice {
                name: choice_name,
                slot: choice.item.slot.clone(),
                item_id: choice.item.id,
                reason:
                    "Missing Raidbots item metadata (download Raidbots data to verify legality)"
                        .into(),
            });
            continue;
        };

        let slots_to_try: Vec<&str> = match choice.item.slot.as_str() {
            "finger1" | "finger2" => vec!["finger1", "finger2"],
            "trinket1" | "trinket2" => vec!["trinket1", "trinket2"],
            "main_hand" | "off_hand" => match choice_meta.inventory_type {
                14 | 22 | 23 => vec!["off_hand"],
                13 if dual_wield => vec!["main_hand", "off_hand"],
                17 if is_fury => vec!["main_hand", "off_hand"],
                _ => vec![choice.item.slot.as_str()],
            },
            s => vec![s],
        };

        let handedness = if matches!(choice.item.slot.as_str(), "main_hand" | "off_hand") {
            classify_bag_weapon(
                &parsed.class_token,
                &parsed.spec,
                choice.item.id,
                choice.name.as_deref(),
                item_meta,
            )
        } else {
            WeaponHandedness::Unknown
        };
        let clean_val = choice.item.to_simc_value();

        let mut emitted = false;
        let mut last_reason: Option<String> = None;

        for slot in slots_to_try {
            if slot == "off_hand"
                && (!allow_off_hand || (!is_fury && handedness != WeaponHandedness::OneHand))
            {
                last_reason = Some(
                    "Cannot equip off-hand with current weapon setup (e.g. 2H equipped or non-OH spec)"
                        .into(),
                );
                continue;
            }
            let mut clear_off_hand = false;
            if slot == "main_hand" && !is_fury {
                match handedness {
                    WeaponHandedness::TwoHand => clear_off_hand = true,
                    WeaponHandedness::OneHand => {}
                    WeaponHandedness::Unknown => {
                        if equipped_by_slot.contains_key("off_hand") {
                            last_reason = Some(
                                "Cannot verify weapon handedness while off-hand is equipped".into(),
                            );
                            continue;
                        }
                    }
                }
            }

            let touched_weapon = matches!(slot, "main_hand" | "off_hand");
            let mut final_loadout = base_loadout.clone();
            final_loadout.insert(
                slot,
                (choice.item.id, choice.item.has_active_embellishment()),
            );
            if clear_off_hand {
                final_loadout.remove("off_hand");
            }
            if loadout_violates_constraints(&final_loadout, item_meta, touched_weapon) {
                last_reason = Some(
                    "Violates equip legality (duplicate unique ring/trinket/weapon, itemLimit, or 2-embellishment cap)"
                        .into(),
                );
                continue;
            }

            if !seen_raw.insert((slot.to_string(), clean_val.clone())) {
                emitted = true;
                continue;
            }

            let short_name = choice
                .name
                .as_deref()
                .map(sanitize_profileset_token)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("item_{}", choice.item.id));
            let ps_name = format!("vault_{slot}_{idx}_{short_name}");
            let safe_label = sanitize_simc_comment(&choice_name);
            body.push_str(&format!("# {safe_label}\n"));
            body.push_str(&format!("profileset.\"{ps_name}\"+={slot}={clean_val}\n"));
            if clear_off_hand {
                body.push_str(&format!("profileset.\"{ps_name}\"+=off_hand=empty\n"));
            }
            meta.push(GeneratedMetaEntry {
                name: ps_name,
                slot: slot.to_string(),
                kind: "vault".to_string(),
                id: choice.item.id,
                item: choice_name.clone(),
                source: "Great Vault".to_string(),
                boss: String::new(),
                owned: false,
                ilvl: choice.ilevel,
            });
            profileset_count += 1;
            emitted = true;
        }

        // DN1: record EVERY Vault choice rejected across all candidate slots in skipped_choices.
        if !emitted {
            skipped_choices.push(SkippedVaultChoice {
                name: choice_name,
                slot: choice.item.slot.clone(),
                item_id: choice.item.id,
                reason: last_reason.unwrap_or_else(|| "Rejected by equip legality rules".into()),
            });
        }
    }

    GeneratedVaultSimInput {
        simc_body: body,
        meta,
        profileset_count,
        skipped_choices,
    }
}

/// Builds bounded (`<= 16`-profileset) `+1`-rank Crest Upgrade profilesets across equipped combat
/// slots (`WP-F7`, `WP-N8`).
///
/// - Excludes `shirt`, `tabard`, non-track items, max-rank (`6/6`) items, and `cost == 0` steps.
/// - Swaps exact track `bonus_id -> next_bonus_id` and updates `ilevel` when `Some(_)`,
///   preserving all enchants, gems, crafted stats, and embellishments.
pub fn generate_crest_sim_input(
    parsed: &ParsedSimc,
    upgrade_catalog: &UpgradeCatalog,
) -> GeneratedCrestSimInput {
    let mut body = parsed.render_simc();
    body.push_str("\n# Nem Sim Coach — Crest Upgrades (+1 rank)\n");
    let mut candidates = Vec::new();
    let mut seen_slots: HashSet<&str> = HashSet::new();

    for item in &parsed.equipped_items {
        if !simc_input::is_slot(&item.slot) || !seen_slots.insert(item.slot.as_str()) {
            continue;
        }
        let Some(decoded) = upgrade_catalog.decode_item(&item.bonus_ids) else {
            continue;
        };
        let Some(step) = decoded.next_step else {
            continue;
        };
        if step.cost == 0 {
            continue;
        }

        let mut upgraded = item.clone();
        let mut replaced_bonus = false;
        for b in &mut upgraded.bonus_ids {
            if *b == decoded.bonus_id {
                *b = step.next_bonus_id;
                replaced_bonus = true;
                break;
            }
        }
        if !replaced_bonus {
            continue;
        }
        if let Some(next_ilvl) = step.next_ilvl {
            upgraded.ilevel = Some(next_ilvl);
        }

        let ps_name = format!("crest_{}_{}", item.slot, item.id);
        let label = format!(
            "{}: {} -> {}",
            crate::wow::slot_label(&item.slot),
            decoded.full_name,
            step.next_full_name
        );
        let safe_label = sanitize_simc_comment(&label);
        body.push_str(&format!("# {safe_label}\n"));
        body.push_str(&format!(
            "profileset.\"{ps_name}\"+={}={}\n",
            upgraded.slot,
            upgraded.to_simc_value()
        ));
        candidates.push(CrestCandidateMeta {
            profileset_name: ps_name,
            slot: item.slot.clone(),
            item_id: item.id,
            label,
            from_full_name: decoded.full_name,
            to_full_name: step.next_full_name,
            from_ilvl: item.ilevel.or(decoded.item_level),
            to_ilvl: step.next_ilvl,
            currency_id: step.currency_id,
            currency_name: step.currency_name,
            cost: step.cost,
        });
        if candidates.len() >= simc_input::SLOTS.len() {
            break;
        }
    }

    let profileset_count = candidates.len();
    GeneratedCrestSimInput {
        simc_body: body,
        candidates,
        profileset_count,
    }
}

/// Builds the `.simc` input (regenerated strictly from validated `ParsedSimc` structs +
/// profilesets/scale factors) and optional `meta.json` entries using caller-supplied item metadata
/// and Droptimizer candidates.
pub fn generate_simc_input_with_meta(
    parsed: &ParsedSimc,
    sim_type: SimType,
    drop_ilvl: Option<u32>,
    item_meta: &HashMap<u32, ItemMeta>,
    droptimizer_pool: Option<&DroptimizerPool>,
) -> Result<GeneratedSimInput, String> {
    let mut body = parsed.render_simc();
    body.push('\n');
    let mut meta = Vec::new();
    let mut profileset_count = 0usize;
    let equipped_by_slot: HashMap<&str, &ValidatedItem> = parsed
        .equipped_items
        .iter()
        .map(|it| (it.slot.as_str(), it))
        .collect();
    let base_loadout: HashMap<&str, (u32, bool)> = parsed
        .equipped_items
        .iter()
        .map(|it| (it.slot.as_str(), (it.id, it.has_active_embellishment())))
        .collect();

    match sim_type {
        SimType::QuickSim => {}
        SimType::StatWeights => {
            body.push_str("# Nem Sim Coach — Stat Weights\n");
            body.push_str("calculate_scale_factors=1\n");
            body.push_str("scale_only=agility,strength,intellect,crit,haste,mastery,vers\n");
        }
        SimType::TopGear => {
            let is_fury = parsed.class_token == "warrior" && parsed.spec == "fury";
            let equipped_mh_meta = equipped_by_slot
                .get("main_hand")
                .and_then(|eq| item_meta.get(&eq.id))
                .map(|m| (m.inventory_type, m.item_subclass));
            let allow_off_hand = allow_droptimizer_off_hand(
                &parsed.class_token,
                &parsed.spec,
                equipped_by_slot.contains_key("main_hand"),
                equipped_by_slot.contains_key("off_hand"),
                equipped_mh_meta,
            );

            body.push_str("# Nem Sim Coach — Top Gear (Pass 1: single-slot bag swaps)\n");
            let mut seen_raw: HashSet<(String, String)> = HashSet::new();
            for (idx, bag) in parsed.bag_items.iter().enumerate() {
                if !simc_input::is_slot(&bag.item.slot) {
                    continue;
                }
                let bag_handedness = if matches!(bag.item.slot.as_str(), "main_hand" | "off_hand") {
                    classify_bag_weapon(
                        &parsed.class_token,
                        &parsed.spec,
                        bag.item.id,
                        bag.name.as_deref(),
                        item_meta,
                    )
                } else {
                    WeaponHandedness::Unknown
                };
                let clean_val = bag.item.to_simc_value();
                let slots_to_try: Vec<&str> = match bag.item.slot.as_str() {
                    "finger1" | "finger2" => vec!["finger1", "finger2"],
                    "trinket1" | "trinket2" => vec!["trinket1", "trinket2"],
                    s => vec![s],
                };
                for slot in slots_to_try {
                    if slot == "off_hand"
                        && (!allow_off_hand
                            || (!is_fury && bag_handedness != WeaponHandedness::OneHand))
                    {
                        continue;
                    }
                    let mut clear_off_hand = false;
                    if slot == "main_hand" && !is_fury {
                        match bag_handedness {
                            WeaponHandedness::TwoHand => clear_off_hand = true,
                            WeaponHandedness::OneHand => {}
                            WeaponHandedness::Unknown => {
                                // Fail closed: never swap an unverified bag weapon into main_hand
                                // while an off_hand remains equipped.
                                if equipped_by_slot.contains_key("off_hand") {
                                    continue;
                                }
                            }
                        }
                    }
                    let touched_weapon = matches!(slot, "main_hand" | "off_hand");
                    let mut final_loadout = base_loadout.clone();
                    final_loadout.insert(slot, (bag.item.id, bag.item.has_active_embellishment()));
                    if clear_off_hand {
                        final_loadout.remove("off_hand");
                    }
                    if loadout_violates_constraints(&final_loadout, item_meta, touched_weapon) {
                        continue;
                    }
                    if !seen_raw.insert((slot.to_string(), clean_val.clone())) {
                        continue;
                    }
                    let short_name = bag
                        .name
                        .as_deref()
                        .map(sanitize_profileset_token)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| format!("item_{}", bag.item.id));
                    let ps_name = format!("bag_{slot}_{idx}_{short_name}");
                    if let Some(label) = &bag.name {
                        let safe_label = sanitize_simc_comment(label);
                        body.push_str(&format!("# {safe_label}\n"));
                    }
                    body.push_str(&format!("profileset.\"{ps_name}\"+={slot}={clean_val}\n"));
                    if clear_off_hand {
                        body.push_str(&format!("profileset.\"{ps_name}\"+=off_hand=empty\n"));
                    }
                    meta.push(GeneratedMetaEntry {
                        name: ps_name,
                        slot: slot.to_string(),
                        kind: "owned".to_string(),
                        id: bag.item.id,
                        item: bag
                            .name
                            .clone()
                            .unwrap_or_else(|| format!("Item {}", bag.item.id)),
                        source: "Owned".to_string(),
                        boss: String::new(),
                        owned: true,
                        ilvl: bag.ilevel,
                    });
                    profileset_count += 1;
                }
            }
        }
        SimType::Droptimizer => {
            let Some(pool) = droptimizer_pool else {
                return Err(
                    "Raidbots item data is required for Droptimizer. Click Download Raidbots Data above."
                        .into(),
                );
            };
            let target_ilvl = drop_ilvl
                .unwrap_or_else(|| {
                    parsed
                        .avg_ilvl
                        .unwrap_or_else(|| DropTrack::Myth.default_ilvl())
                        .max(200)
                })
                .clamp(1, 999);
            let dual_wield = spec_dual_wields(&parsed.class_token, &parsed.spec);
            let is_fury = parsed.class_token == "warrior" && parsed.spec == "fury";
            let is_outlaw = parsed.class_token == "rogue" && parsed.spec == "outlaw";
            let allow_off_hand = allow_droptimizer_off_hand(
                &parsed.class_token,
                &parsed.spec,
                equipped_by_slot.contains_key("main_hand"),
                equipped_by_slot.contains_key("off_hand"),
                pool.equipped_main_hand,
            );
            body.push_str(&format!(
                "# Nem Sim Coach — Droptimizer (ilvl {target_ilvl})\n"
            ));
            let mut seen_key: HashSet<(String, u32)> = HashSet::new();
            for cand in &pool.candidates {
                let (slots_to_try, clear_off_hand): (Vec<&str>, bool) = match cand.slot.as_str() {
                    "finger" => (vec!["finger1", "finger2"], false),
                    "trinket" => (vec!["trinket1", "trinket2"], false),
                    "weapon" => match cand.inventory_type {
                        13 if dual_wield => (vec!["main_hand", "off_hand"], false),
                        17 if is_fury => (vec!["main_hand", "off_hand"], false),
                        17 => (vec!["main_hand"], true),
                        _ => (vec!["main_hand"], false),
                    },
                    "ranged" => (
                        vec!["main_hand"],
                        is_two_handed_weapon(cand.inventory_type, cand.item_subclass),
                    ),
                    s => (vec![s], false),
                };
                let cand_ilvl = cand
                    .max_fixed_ilvl
                    .map_or(target_ilvl, |cap| target_ilvl.min(cap));
                for slot in slots_to_try {
                    if !simc_input::is_slot(slot) {
                        continue;
                    }
                    if slot == "off_hand" && !allow_off_hand {
                        continue;
                    }
                    if slot == "main_hand" && is_outlaw && cand.item_subclass == 15 {
                        continue;
                    }
                    let touched_weapon = matches!(slot, "main_hand" | "off_hand");
                    let mut final_loadout = base_loadout.clone();
                    final_loadout.insert(slot, (cand.id, false));
                    if clear_off_hand && slot == "main_hand" {
                        final_loadout.remove("off_hand");
                    }
                    if loadout_violates_constraints(&final_loadout, item_meta, touched_weapon) {
                        continue;
                    }
                    if !seen_key.insert((slot.to_string(), cand.id)) {
                        continue;
                    }
                    let token = sanitize_profileset_token(&cand.name);
                    let ps_name = format!("drop_{slot}_{}_{token}", cand.id);
                    let safe_name = sanitize_simc_comment(&cand.name);
                    let safe_source = sanitize_simc_comment(&cand.source);
                    let mut item_val = format!(",id={},ilevel={cand_ilvl}", cand.id);
                    if let Some(eq) = equipped_by_slot.get(slot) {
                        if let Some(eid) = eq.enchant_id {
                            item_val.push_str(&format!(",enchant_id={eid}"));
                        } else if let Some(ref enc) = eq.enchant {
                            item_val.push_str(&format!(",enchant={enc}"));
                        }
                        let max_gems = if cand.id == eq.id {
                            eq.gem_ids
                                .len()
                                .max(cand.socket_count)
                                .max(usize::from(eq.gems.is_some()))
                        } else {
                            cand.socket_count.max(socketable_slot_cap(slot))
                        };
                        if max_gems > 0 {
                            if !eq.gem_ids.is_empty() {
                                let n = eq.gem_ids.len().min(max_gems);
                                item_val.push_str(",gem_id=");
                                item_val.push_str(&join_u32(&eq.gem_ids[..n]));
                            } else if let Some(ref g) = eq.gems {
                                item_val.push_str(&format!(",gems={g}"));
                            }
                        }
                    }
                    body.push_str(&format!("# {safe_name} ({safe_source})\n"));
                    body.push_str(&format!("profileset.\"{ps_name}\"+={slot}={item_val}\n"));
                    if clear_off_hand && slot == "main_hand" {
                        body.push_str(&format!("profileset.\"{ps_name}\"+=off_hand=empty\n"));
                    }
                    meta.push(GeneratedMetaEntry {
                        name: ps_name,
                        slot: slot.to_string(),
                        kind: "drop".to_string(),
                        id: cand.id,
                        item: cand.name.clone(),
                        source: cand.source.clone(),
                        boss: cand.boss.clone(),
                        owned: false,
                        ilvl: Some(cand_ilvl),
                    });
                    profileset_count += 1;
                }
            }
        }
    }

    Ok(GeneratedSimInput {
        simc_body: body,
        meta,
        profileset_count,
    })
}

/// Builds Top Gear Pass 2 multi-slot combinations from the best winning single-slot swaps of
/// Pass 1 across distinct slots (preventing illegal 2H+OH pairings, unique-equipped weapon
/// duplicates, paired ring/trinket duplicates, and `itemLimit` / embellishment cap violations).
/// Returns `None` if fewer than 2 distinct slots improved or no legal combinations remain.
pub fn build_top_gear_combo_pass_with_meta(
    parsed: &ParsedSimc,
    pass1_meta: &[GeneratedMetaEntry],
    pass1_stages: &[(Tag, Stage)],
    max_slots: usize,
    max_combos: usize,
    item_meta: &HashMap<u32, ItemMeta>,
) -> Option<GeneratedSimInput> {
    let max_slots = max_slots.min(6);
    if pass1_stages.is_empty() || max_slots < 2 || max_combos == 0 {
        return None;
    }

    struct Winner {
        slot: String,
        bag_idx: usize,
        item_id: u32,
        has_embellishment: bool,
        handedness: WeaponHandedness,
        label: String,
        simc_val: String,
        avg_pct: f64,
    }

    let mut meta_by_name: HashMap<&str, &GeneratedMetaEntry> = HashMap::new();
    for m in pass1_meta {
        meta_by_name.insert(m.name.as_str(), m);
    }

    let mut pct_sums: HashMap<String, (f64, usize)> = HashMap::new();
    for (_, st) in pass1_stages {
        if st.mean <= 0.0 {
            continue;
        }
        for set in &st.sets {
            let pct = (set.mean - st.mean) / st.mean * 100.0;
            let e = pct_sums.entry(set.name.clone()).or_insert((0.0, 0));
            e.0 += pct;
            e.1 += 1;
        }
    }

    let mut candidates: Vec<Winner> = Vec::new();
    for (ps_name, (sum, count)) in pct_sums {
        if count == 0 {
            continue;
        }
        let avg_pct = sum / count as f64;
        if avg_pct <= 0.0 {
            continue;
        }
        let Some(m) = meta_by_name.get(ps_name.as_str()) else {
            continue;
        };
        let prefix = format!("bag_{}_", m.slot);
        let Some(rest) = ps_name.strip_prefix(&prefix) else {
            continue;
        };
        let Some(idx_str) = rest.split('_').next() else {
            continue;
        };
        let Ok(bag_idx) = idx_str.parse::<usize>() else {
            continue;
        };
        let Some(bag) = parsed.bag_items.get(bag_idx) else {
            continue;
        };
        let handedness = if matches!(m.slot.as_str(), "main_hand" | "off_hand") {
            classify_bag_weapon(
                &parsed.class_token,
                &parsed.spec,
                bag.item.id,
                bag.name.as_deref(),
                item_meta,
            )
        } else {
            WeaponHandedness::Unknown
        };
        candidates.push(Winner {
            slot: m.slot.clone(),
            bag_idx,
            item_id: bag.item.id,
            has_embellishment: bag.item.has_active_embellishment(),
            handedness,
            label: m.item.clone(),
            simc_val: bag.item.to_simc_value(),
            avg_pct,
        });
    }

    candidates.sort_by(|a, b| {
        b.avg_pct
            .total_cmp(&a.avg_pct)
            .then_with(|| a.slot.cmp(&b.slot))
            .then_with(|| a.bag_idx.cmp(&b.bag_idx))
    });

    let mut chosen_slots: HashSet<String> = HashSet::new();
    let mut chosen_bags: HashSet<usize> = HashSet::new();
    let mut winners: Vec<Winner> = Vec::new();
    for cand in candidates {
        if chosen_slots.contains(&cand.slot) || chosen_bags.contains(&cand.bag_idx) {
            continue;
        }
        if let Some(other) = paired_slot(&cand.slot)
            && winners
                .iter()
                .any(|w| w.slot == other && w.item_id == cand.item_id)
        {
            continue;
        }
        chosen_slots.insert(cand.slot.clone());
        chosen_bags.insert(cand.bag_idx);
        winners.push(cand);
        if winners.len() >= max_slots {
            break;
        }
    }

    if winners.len() < 2 {
        return None;
    }

    let is_fury = parsed.class_token == "warrior" && parsed.spec == "fury";
    let base_loadout: HashMap<&str, (u32, bool)> = parsed
        .equipped_items
        .iter()
        .map(|it| (it.slot.as_str(), (it.id, it.has_active_embellishment())))
        .collect();
    let equipped_mh_meta = base_loadout
        .get("main_hand")
        .and_then(|(id, _)| item_meta.get(id))
        .map(|m| (m.inventory_type, m.item_subclass));
    let allow_equipped_oh = allow_droptimizer_off_hand(
        &parsed.class_token,
        &parsed.spec,
        base_loadout.contains_key("main_hand"),
        base_loadout.contains_key("off_hand"),
        equipped_mh_meta,
    );

    let combo_is_illegal = |combo: &[usize]| -> bool {
        let mh_winner = combo
            .iter()
            .copied()
            .find(|&i| winners[i].slot == "main_hand");
        let oh_winner = combo
            .iter()
            .copied()
            .find(|&i| winners[i].slot == "off_hand");

        let mut clear_off_hand = false;
        if !is_fury {
            if let Some(oh_i) = oh_winner
                && winners[oh_i].handedness != WeaponHandedness::OneHand
            {
                return true;
            }
            if let Some(mh_i) = mh_winner {
                match winners[mh_i].handedness {
                    WeaponHandedness::TwoHand => {
                        if oh_winner.is_some() {
                            return true;
                        }
                        clear_off_hand = true;
                    }
                    WeaponHandedness::Unknown => {
                        if oh_winner.is_some() || base_loadout.contains_key("off_hand") {
                            return true;
                        }
                    }
                    WeaponHandedness::OneHand => {}
                }
            } else if oh_winner.is_some() && !allow_equipped_oh {
                return true;
            }
        }

        let touched_weapon = mh_winner.is_some() || oh_winner.is_some();
        let mut final_loadout = base_loadout.clone();
        for &i in combo {
            final_loadout.insert(
                winners[i].slot.as_str(),
                (winners[i].item_id, winners[i].has_embellishment),
            );
        }
        if clear_off_hand {
            final_loadout.remove("off_hand");
        }
        loadout_violates_constraints(&final_loadout, item_meta, touched_weapon)
    };

    let n = winners.len();
    let mut combos: Vec<Vec<usize>> = Vec::new();
    if n >= 2 && combos.len() < max_combos {
        let full: Vec<usize> = (0..n).collect();
        if !combo_is_illegal(&full) {
            combos.push(full);
        }
    }
    fn gen_subsets<F: Fn(&[usize]) -> bool>(
        start: usize,
        n: usize,
        k: usize,
        max_combos: usize,
        cur: &mut Vec<usize>,
        out: &mut Vec<Vec<usize>>,
        is_illegal: &F,
    ) {
        if out.len() >= max_combos {
            return;
        }
        if cur.len() == k {
            if !is_illegal(cur) && !out.contains(cur) {
                out.push(cur.clone());
            }
            return;
        }
        let needed = k - cur.len();
        if n.saturating_sub(start) < needed {
            return;
        }
        for i in start..n {
            if out.len() >= max_combos {
                return;
            }
            cur.push(i);
            gen_subsets(i + 1, n, k, max_combos, cur, out, is_illegal);
            cur.pop();
        }
    }
    for k in 2..n {
        if combos.len() >= max_combos {
            break;
        }
        let mut cur = Vec::with_capacity(k);
        gen_subsets(
            0,
            n,
            k,
            max_combos,
            &mut cur,
            &mut combos,
            &combo_is_illegal,
        );
    }
    if combos.is_empty() {
        return None;
    }

    let mut body = parsed.render_simc();
    body.push_str("\n# Nem Sim Coach — Top Gear (Pass 2: winning slot combinations)\n");
    let mut profileset_count = 0usize;
    for (ci, combo) in combos.iter().enumerate() {
        let title_parts: Vec<&str> = combo.iter().map(|&i| winners[i].label.as_str()).collect();
        let slot_tokens: Vec<&str> = combo.iter().map(|&i| winners[i].slot.as_str()).collect();
        let ps_name = format!(
            "combo_{}_{}",
            ci + 1,
            sanitize_profileset_token(&slot_tokens.join("_"))
        );
        let safe_combo = sanitize_simc_comment(&title_parts.join(" + "));
        body.push_str(&format!("# Combo: {safe_combo}\n"));
        let mut clear_off_hand = false;
        for &i in combo {
            let w = &winners[i];
            body.push_str(&format!(
                "profileset.\"{ps_name}\"+={}={}\n",
                w.slot, w.simc_val
            ));
            if !is_fury && w.slot == "main_hand" && w.handedness == WeaponHandedness::TwoHand {
                clear_off_hand = true;
            }
        }
        if clear_off_hand {
            body.push_str(&format!("profileset.\"{ps_name}\"+=off_hand=empty\n"));
        }
        profileset_count += 1;
    }

    Some(GeneratedSimInput {
        simc_body: body,
        meta: Vec::new(),
        profileset_count,
    })
}

/// Appends profileset results from a Pass 2 JSON2 document into a Pass 1 JSON2 document.
pub fn merge_stage_json_profilesets(base_json: &str, extra_json: &str) -> Result<String, String> {
    let mut base: serde_json::Value =
        serde_json::from_str(base_json).map_err(|e| format!("parse base stage json: {e}"))?;
    let extra: serde_json::Value =
        serde_json::from_str(extra_json).map_err(|e| format!("parse pass2 stage json: {e}"))?;
    let extra_results = extra
        .pointer("/sim/profilesets/results")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if extra_results.is_empty() {
        return Ok(base_json.to_string());
    }
    let sim = base
        .get_mut("sim")
        .and_then(|v| v.as_object_mut())
        .ok_or_else(|| "base json missing sim object".to_string())?;
    let ps = sim
        .entry("profilesets")
        .or_insert_with(|| serde_json::json!({ "results": [] }));
    let ps_obj = ps
        .as_object_mut()
        .ok_or_else(|| "base json profilesets is not an object".to_string())?;
    let res_val = ps_obj
        .entry("results")
        .or_insert_with(|| serde_json::Value::Array(Vec::new()));
    let res_arr = res_val
        .as_array_mut()
        .ok_or_else(|| "base json profilesets.results is not an array".to_string())?;
    res_arr.extend(extra_results);
    serde_json::to_string(&base).map_err(|e| format!("serialize merged json: {e}"))
}

fn sanitize_simc_comment(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() && *c != '\n' && *c != '\r')
        .collect()
}

fn sanitize_profileset_token(s: &str) -> String {
    let mut out = String::new();
    let mut prev_us = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            prev_us = false;
        } else if !out.is_empty() && !prev_us {
            out.push('_');
            prev_us = true;
        }
        if out.len() >= 28 {
            break;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    out
}

/// Built-in default M+ DungeonRoute template when a character folder has no custom `route.simc`.
pub fn default_route_simc(ally_ilvl: u32) -> String {
    format!(
        r#"fight_style=DungeonRoute
dungeon_route_simple_dps_members=0
dungeon_route_smart_targeting=1
merge_enemy_priority_dmg=1
single_actor_batch=0
max_time=99999
override.bloodlust=0
override.arcane_intellect=0
override.power_word_fortitude=0
override.mark_of_the_wild=0
override.battle_shout=0
override.mystic_touch=0
override.chaos_brand=0
override.skyfury=0
override.hunters_mark=0
override.bleeding=0
raid_events=/pull,pull=01,bloodlust=1,shared_health=0,delay=0,enemies="trash":6c:Humanoid:16|"heavy":31c:Humanoid:7|"elite":73c:Humanoid:9
raid_events+=/pull,pull=02,bloodlust=0,shared_health=0,delay=5,enemies="trash":6c:Humanoid:12|"heavy":31c:Humanoid:5|"elite":73c:Humanoid:7
raid_events+=/pull,pull=03,bloodlust=0,shared_health=0,delay=5,enemies="trash":6c:Humanoid:7|"heavy":31c:Humanoid:2|"elite":73c:Humanoid:3
raid_events+=/pull,pull=04,bloodlust=0,shared_health=0,delay=5,enemies="chunk":31c:Humanoid:2
raid_events+=/pull,pull=05,bloodlust=0,shared_health=0,delay=5,enemies="BOSS_1":116c:Humanoid|"btrash":6c:Humanoid:2
raid_events+=/pull,pull=06,bloodlust=1,shared_health=0,delay=5,enemies="trash":6c:Humanoid:7|"heavy":31c:Humanoid:2|"elite":73c:Humanoid:3
raid_events+=/pull,pull=07,bloodlust=0,shared_health=0,delay=5,enemies="trash":6c:Humanoid:5|"heavy":31c:Humanoid:2|"elite":73c:Humanoid:3
raid_events+=/pull,pull=08,bloodlust=0,shared_health=0,delay=5,enemies="chunk":73c:Humanoid:1
raid_events+=/pull,pull=09,bloodlust=0,shared_health=0,delay=5,enemies="BOSS_2":116c:Humanoid|"btrash":6c:Humanoid:6|"bheavy":31c:Humanoid:1|"cob":93c:Humanoid:1
raid_events+=/pull,pull=10,bloodlust=0,shared_health=0,delay=5,enemies="trash":6c:Humanoid:7|"heavy":31c:Humanoid:2|"elite":73c:Humanoid:3
raid_events+=/pull,pull=11,bloodlust=0,shared_health=0,delay=5,enemies="trash":6c:Humanoid:4|"heavy":31c:Humanoid:2|"elite":73c:Humanoid:2
raid_events+=/pull,pull=12,bloodlust=0,shared_health=0,delay=5,enemies="chunk":31c:Humanoid:2
raid_events+=/pull,pull=13,bloodlust=1,shared_health=0,delay=5,enemies="BOSS_3":116c:Humanoid|"btrash":6c:Humanoid:4
player_simplified=Ally1
variant=default
item_level={ally_ilvl}
player_simplified=Ally2
variant=default
item_level={ally_ilvl}
"#
    )
}

/// Normalizes requested stages for `class_token`, deduplicating while preserving order.
/// Demon Hunters remap `Tag::Slice` (`DungeonSlice`) to `Tag::Route` (`DungeonRoute`) because
/// SimulationCraft 1210.01 marks Demon Hunter `DungeonSlice` results inaccurate.
pub fn normalize_stages_for_class(class_token: &str, stages: &[Tag]) -> Vec<Tag> {
    let source: &[Tag] = if stages.is_empty() {
        &[Tag::T1, Tag::T5, Tag::Route]
    } else {
        stages
    };
    let is_dh = class_token.eq_ignore_ascii_case("demonhunter");
    let mut out = Vec::with_capacity(source.len());
    for &t in source {
        let mapped = if is_dh && t == Tag::Slice {
            Tag::Route
        } else {
            t
        };
        if !out.contains(&mapped) {
            out.push(mapped);
        }
    }
    out
}

/// Formats a `.simc` file path argument for SimulationCraft.
/// Paths containing `=` must be prefixed with `input=` so SimC does not misparse them as `option=value`.
fn format_simc_input_arg(path: &Path) -> String {
    let s = path.to_string_lossy();
    if s.contains('=') {
        format!("input={s}")
    } else {
        s.into_owned()
    }
}

/// Builds the SimulationCraft CLI arguments for a single stage.
pub fn build_stage_args(
    input_simc: &Path,
    tag: Tag,
    route_file: Option<&Path>,
    json2_out: &Path,
    sim_type: SimType,
    class_token: &str,
) -> Vec<String> {
    let effective_tag = if tag == Tag::Slice && class_token.eq_ignore_ascii_case("demonhunter") {
        Tag::Route
    } else {
        tag
    };
    let mut args = vec![format_simc_input_arg(input_simc)];
    match effective_tag {
        Tag::T1 => {
            args.push("fight_style=Patchwerk".into());
            args.push("desired_targets=1".into());
            args.push("max_time=300".into());
        }
        Tag::T2 => {
            args.push("fight_style=Patchwerk".into());
            args.push("desired_targets=2".into());
            args.push("max_time=300".into());
        }
        Tag::T3 => {
            args.push("fight_style=Patchwerk".into());
            args.push("desired_targets=3".into());
            args.push("max_time=300".into());
        }
        Tag::T5 => {
            args.push("fight_style=Patchwerk".into());
            args.push("desired_targets=5".into());
            args.push("max_time=300".into());
        }
        Tag::T8 => {
            args.push("fight_style=Patchwerk".into());
            args.push("desired_targets=8".into());
            args.push("max_time=90".into());
        }
        Tag::Slice => {
            args.push("fight_style=DungeonSlice".into());
        }
        Tag::Route => {
            if let Some(rf) = route_file {
                args.push(format_simc_input_arg(rf));
            } else {
                args.push("fight_style=DungeonRoute".into());
            }
        }
    }
    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 16))
        .unwrap_or(4);
    args.push(format!("threads={threads}"));
    args.push("process_priority=low".into());
    args.push("progressbar_type=1".into());
    match sim_type {
        SimType::QuickSim => {
            if effective_tag == Tag::Route {
                args.push("iterations=200".into());
            } else {
                args.push("iterations=1000".into());
            }
        }
        SimType::StatWeights => {
            args.push("calculate_scale_factors=1".into());
            if effective_tag == Tag::Route {
                args.push("iterations=400".into());
            } else {
                args.push("iterations=2000".into());
            }
        }
        SimType::TopGear | SimType::Droptimizer => {
            args.push("profileset_work_threads=2".into());
            if effective_tag == Tag::Route {
                args.push("target_error=0.3".into());
            } else {
                args.push("target_error=0.2".into());
            }
        }
    }
    args.push(format!("json2={}", json2_out.to_string_lossy()));
    args.push(if cfg!(windows) {
        "output=nul".into()
    } else {
        "output=/dev/null".into()
    });
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::simc_profile::{ItemLimit, parse_simc_text, parse_validated_item_line};

    const SAMPLE_ROGUE: &str = r#"
# Nemreaper - Subtlety - 2026-12-06 14:08 - US/Tichondrius
rogue="Nemreaper"
level=90
spec=subtlety
talents=CUQA5HmDzx68KWyrW
# Chosen Bloodslayer's Spirit Shroud (334)
head=,id=271510,bonus_id=6652/12854
# Pendant of Malefic Fury (341)
neck=,id=251142,gem_id=240983
### Gear from Bags
#
# Speakeasy Shroud (328)
# back=,id=251132,bonus_id=12843/6652
#
# Signet of Testing (334)
# finger1=,id=251136,bonus_id=6652
"#;

    #[test]
    fn generates_all_four_sim_modes_and_all_five_stage_commands() {
        let parsed = parse_simc_text(SAMPLE_ROGUE).unwrap();
        let empty = HashMap::new();

        // Quick Sim
        let qs =
            generate_simc_input_with_meta(&parsed, SimType::QuickSim, None, &empty, None).unwrap();
        assert_eq!(qs.profileset_count, 0);
        assert!(qs.simc_body.contains("rogue=\"Nemreaper\""));

        // Stat Weights
        let sw = generate_simc_input_with_meta(&parsed, SimType::StatWeights, None, &empty, None)
            .unwrap();
        assert!(sw.simc_body.contains("calculate_scale_factors=1"));

        // Top Gear (1 back + 1 ring tested in both finger1 & finger2 = 3 profilesets)
        let tg =
            generate_simc_input_with_meta(&parsed, SimType::TopGear, None, &empty, None).unwrap();
        assert_eq!(tg.profileset_count, 3);
        assert!(
            tg.simc_body
                .contains("profileset.\"bag_back_0_Speakeasy_Shroud\"+=back=")
        );
        assert!(
            tg.simc_body
                .contains("profileset.\"bag_finger1_1_Signet_of_Testing\"+=finger1=")
        );
        assert!(
            tg.simc_body
                .contains("profileset.\"bag_finger2_1_Signet_of_Testing\"+=finger2=")
        );
        assert!(tg.meta.iter().all(|m| m.owned));

        // Droptimizer with caller-supplied pool
        let pool = DroptimizerPool {
            candidates: vec![DropCandidate {
                id: 158366,
                name: "Charged Band".into(),
                slot: "finger".into(),
                inventory_type: 11,
                item_subclass: 0,
                socket_count: 0,
                max_fixed_ilvl: None,
                source: "M+".into(),
                boss: "Temple / Galvazzt".into(),
            }],
            equipped_main_hand: None,
        };
        let dr = generate_simc_input_with_meta(
            &parsed,
            SimType::Droptimizer,
            Some(DropTrack::Hero.default_ilvl()),
            &empty,
            Some(&pool),
        )
        .unwrap();
        assert_eq!(dr.profileset_count, 2); // ring -> finger1 + finger2
        assert!(dr.simc_body.contains("id=158366,ilevel=321"));
        assert_eq!(dr.meta[0].ilvl, Some(321));
        assert_eq!(DropTrack::Veteran.default_ilvl(), 295);
        assert_eq!(DropTrack::Champion.default_ilvl(), 308);
        assert_eq!(DropTrack::Hero.default_ilvl(), 321);
        assert_eq!(DropTrack::Myth.default_ilvl(), 334);
        assert_eq!(DropTrack::Custom.default_ilvl(), 334);
        assert_eq!(DropTrack::from_ilvl(295), DropTrack::Veteran);
        assert_eq!(DropTrack::from_ilvl(308), DropTrack::Champion);
        assert_eq!(DropTrack::from_ilvl(321), DropTrack::Hero);
        assert_eq!(DropTrack::from_ilvl(334), DropTrack::Myth);
        assert_eq!(DropTrack::from_ilvl(328), DropTrack::Custom);
        assert_eq!(dr.meta[0].source, "M+");
        assert_eq!(dr.meta[0].boss, "Temple / Galvazzt");

        // Missing pool errors cleanly
        assert!(
            generate_simc_input_with_meta(&parsed, SimType::Droptimizer, Some(334), &empty, None)
                .is_err()
        );

        // Stage command args for all tags — Route still preserves mode-specific options!
        let inp = Path::new("in.simc");
        let out = Path::new("out.json");
        let rf = Path::new("route.simc");
        assert!(
            build_stage_args(inp, Tag::T1, None, out, SimType::TopGear, "rogue")
                .contains(&"desired_targets=1".to_string())
        );
        assert!(
            build_stage_args(inp, Tag::T2, None, out, SimType::TopGear, "rogue")
                .contains(&"desired_targets=2".to_string())
        );
        assert!(
            build_stage_args(inp, Tag::T3, None, out, SimType::TopGear, "rogue")
                .contains(&"desired_targets=3".to_string())
        );
        assert!(
            build_stage_args(inp, Tag::T5, None, out, SimType::TopGear, "rogue")
                .contains(&"desired_targets=5".to_string())
        );
        assert!(
            build_stage_args(inp, Tag::T8, None, out, SimType::TopGear, "rogue")
                .contains(&"desired_targets=8".to_string())
        );
        assert!(
            build_stage_args(inp, Tag::Slice, None, out, SimType::TopGear, "rogue")
                .contains(&"fight_style=DungeonSlice".to_string())
        );
        let rt_tg = build_stage_args(inp, Tag::Route, Some(rf), out, SimType::TopGear, "rogue");
        assert!(rt_tg.contains(&"route.simc".to_string()));
        assert!(rt_tg.contains(&"profileset_work_threads=2".to_string()));
        assert!(rt_tg.contains(&"target_error=0.3".to_string()));
        let rt_sw = build_stage_args(
            inp,
            Tag::Route,
            Some(rf),
            out,
            SimType::StatWeights,
            "rogue",
        );
        assert!(rt_sw.contains(&"calculate_scale_factors=1".to_string()));
        assert!(rt_sw.contains(&"iterations=400".to_string()));
    }

    #[test]
    fn top_gear_pass2_builds_winning_slot_combos_and_merges_json() {
        let parsed = parse_simc_text(SAMPLE_ROGUE).unwrap();
        let empty = HashMap::new();
        let pass1 =
            generate_simc_input_with_meta(&parsed, SimType::TopGear, None, &empty, None).unwrap();
        let stage = crate::simc_json::parse_stage(
            r#"{
                "version": "1210-01",
                "sim": {
                    "options": { "fight_style": "Patchwerk", "desired_targets": 1 },
                    "players": [{
                        "name": "Nemreaper",
                        "specialization": "Subtlety Rogue",
                        "collected_data": { "dps": { "mean": 100000.0, "mean_std_dev": 100.0 } }
                    }],
                    "profilesets": {
                        "results": [
                            { "name": "bag_back_0_Speakeasy_Shroud", "mean": 102500.0, "mean_stddev": 80.0 },
                            { "name": "bag_finger1_1_Signet_of_Testing", "mean": 101800.0, "mean_stddev": 80.0 },
                            { "name": "bag_finger2_1_Signet_of_Testing", "mean": 101200.0, "mean_stddev": 80.0 }
                        ]
                    }
                }
            }"#,
        )
        .unwrap();

        let pass2 = build_top_gear_combo_pass_with_meta(
            &parsed,
            &pass1.meta,
            &[(Tag::T1, stage)],
            4,
            12,
            &empty,
        )
        .expect("expected Pass 2 combo");
        assert_eq!(pass2.profileset_count, 1);
        assert!(
            pass2
                .simc_body
                .contains("profileset.\"combo_1_back_finger1\"+=back=,id=251132")
        );
        assert!(
            pass2
                .simc_body
                .contains("profileset.\"combo_1_back_finger1\"+=finger1=,id=251136")
        );
        assert!(!pass2.simc_body.contains("+=finger2="));

        let base_json = r#"{"sim":{"profilesets":{"results":[{"name":"bag_back_0_Speakeasy_Shroud","mean":102500.0}]}}}"#;
        let extra_json = r#"{"sim":{"profilesets":{"results":[{"name":"combo_1_back_finger1","mean":104500.0}]}}}"#;
        let merged = merge_stage_json_profilesets(base_json, extra_json).unwrap();
        let v: serde_json::Value = serde_json::from_str(&merged).unwrap();
        let arr = v
            .pointer("/sim/profilesets/results")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[1]["name"], "combo_1_back_finger1");
    }

    #[test]
    fn droptimizer_sanitizes_item_name_and_source_comments_to_single_line() {
        let parsed = parse_simc_text(SAMPLE_ROGUE).unwrap();
        let empty = HashMap::new();
        let pool = DroptimizerPool {
            candidates: vec![DropCandidate {
                id: 258001,
                name: "Injected Band\nhtml=evil.html\r\ninput=evil.simc".into(),
                slot: "finger".into(),
                inventory_type: 11,
                item_subclass: 0,
                socket_count: 0,
                max_fixed_ilvl: None,
                source: "Evil Raid\r\ninput=evil.simc\nhtml=raid_pwn.html".into(),
                boss: "Boss\noutput=boss.txt".into(),
            }],
            equipped_main_hand: None,
        };
        let dr = generate_simc_input_with_meta(
            &parsed,
            SimType::Droptimizer,
            Some(334),
            &empty,
            Some(&pool),
        )
        .expect("droptimizer generation should succeed");
        assert_eq!(dr.profileset_count, 2);

        for line in dr.simc_body.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            assert!(
                !trimmed.starts_with("html=")
                    && !trimmed.starts_with("input=")
                    && !trimmed.starts_with("output="),
                "injected SimC directive leaked as executable line: {trimmed}\n{}",
                dr.simc_body
            );
        }
        assert!(dr.simc_body.lines().any(|l| l.starts_with(
            "# Injected Bandhtml=evil.htmlinput=evil.simc (Evil Raidinput=evil.simchtml=raid_pwn.html)"
        )));
        assert!(dr.simc_body.contains(
            "profileset.\"drop_finger1_258001_Injected_Band_html_evil_html\"+=finger1=,id=258001,ilevel=334"
        ));
    }

    #[test]
    fn s2_droptimizer_carries_equipped_enchants_and_socketed_gems_only() {
        let profile = r#"
rogue="Nemreaper"
level=90
spec=subtlety
head=,id=200001,ilevel=330
chest=,id=200002,enchant_id=7364,ilevel=330
finger1=,id=200003,enchant_id=7340,gem_id=240983/240984,ilevel=330
finger2=,id=200004,ilevel=330
main_hand=,id=200005,enchant_id=7451,ilevel=330
off_hand=,id=200006,ilevel=330
"#;
        let parsed = parse_simc_text(profile).unwrap();
        let empty = HashMap::new();
        let pool = DroptimizerPool {
            candidates: vec![
                DropCandidate {
                    id: 300001,
                    name: "Plain Helm".into(),
                    slot: "head".into(),
                    inventory_type: 1,
                    item_subclass: 2,
                    socket_count: 0,
                    max_fixed_ilvl: None,
                    source: "Test Raid".into(),
                    boss: "Boss".into(),
                },
                DropCandidate {
                    id: 300002,
                    name: "Drop Chest".into(),
                    slot: "chest".into(),
                    inventory_type: 5,
                    item_subclass: 2,
                    socket_count: 0,
                    max_fixed_ilvl: None,
                    source: "Test Raid".into(),
                    boss: "Boss".into(),
                },
                DropCandidate {
                    id: 300003,
                    name: "Unsocketed Ring".into(),
                    slot: "finger".into(),
                    inventory_type: 11,
                    item_subclass: 0,
                    socket_count: 0,
                    max_fixed_ilvl: None,
                    source: "Test Raid".into(),
                    boss: "Boss".into(),
                },
                DropCandidate {
                    id: 300004,
                    name: "Socketed Ring".into(),
                    slot: "finger".into(),
                    inventory_type: 11,
                    item_subclass: 0,
                    socket_count: 1,
                    max_fixed_ilvl: None,
                    source: "Test Raid".into(),
                    boss: "Boss".into(),
                },
                DropCandidate {
                    id: 300005,
                    name: "Drop Dagger".into(),
                    slot: "weapon".into(),
                    inventory_type: 13,
                    item_subclass: 15,
                    socket_count: 0,
                    max_fixed_ilvl: None,
                    source: "Test Raid".into(),
                    boss: "Boss".into(),
                },
            ],
            equipped_main_hand: None,
        };
        let dr = generate_simc_input_with_meta(
            &parsed,
            SimType::Droptimizer,
            Some(334),
            &empty,
            Some(&pool),
        )
        .expect("droptimizer generation should succeed");

        assert!(
            dr.simc_body.contains(
                "profileset.\"drop_head_300001_Plain_Helm\"+=head=,id=300001,ilevel=334\n"
            )
        );
        assert!(dr.simc_body.contains(
            "profileset.\"drop_chest_300002_Drop_Chest\"+=chest=,id=300002,ilevel=334,enchant_id=7364\n"
        ));
        assert!(dr.simc_body.contains(
            "profileset.\"drop_finger1_300003_Unsocketed_Ring\"+=finger1=,id=300003,ilevel=334,enchant_id=7340\n"
        ));
        assert!(dr.simc_body.contains(
            "profileset.\"drop_finger2_300003_Unsocketed_Ring\"+=finger2=,id=300003,ilevel=334\n"
        ));
        assert!(dr.simc_body.contains(
            "profileset.\"drop_finger1_300004_Socketed_Ring\"+=finger1=,id=300004,ilevel=334,enchant_id=7340,gem_id=240983\n"
        ));
        assert!(dr.simc_body.contains(
            "profileset.\"drop_main_hand_300005_Drop_Dagger\"+=main_hand=,id=300005,ilevel=334,enchant_id=7451\n"
        ));
        assert!(dr.simc_body.contains(
            "profileset.\"drop_off_hand_300005_Drop_Dagger\"+=off_hand=,id=300005,ilevel=334\n"
        ));
    }

    #[test]
    fn s3_blocks_duplicate_rings_and_trinkets_across_paired_slots_while_allowing_own_slot_upgrade()
    {
        let profile = r#"
rogue="Nemreaper"
level=90
spec=subtlety
finger1=,id=1001,ilevel=320
finger2=,id=1002,ilevel=320
trinket1=,id=2001,ilevel=320
trinket2=,id=2002,ilevel=320
# Upgrade Trinket X (334)
# trinket1=,id=2002,ilevel=334
# Duplicate Ring A Copy 1 (334)
# finger1=,id=1003,ilevel=334
# Duplicate Ring A Copy 2 (328)
# finger1=,id=1003,ilevel=328
# Back Upgrade (334)
# back=,id=3001,ilevel=334
"#;
        let parsed = parse_simc_text(profile).unwrap();
        let empty = HashMap::new();

        let tg =
            generate_simc_input_with_meta(&parsed, SimType::TopGear, None, &empty, None).unwrap();
        assert!(!tg.simc_body.contains("+=trinket1=,id=2002"));
        assert!(tg.simc_body.contains("+=trinket2=,id=2002,ilevel=334"));

        let stage = crate::simc_json::parse_stage(
            r#"{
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
                            { "name": "bag_finger1_1_Duplicate_Ring_A_Copy_1", "mean": 103000.0, "mean_stddev": 50.0 },
                            { "name": "bag_finger2_2_Duplicate_Ring_A_Copy_2", "mean": 102000.0, "mean_stddev": 50.0 },
                            { "name": "bag_back_3_Back_Upgrade", "mean": 101500.0, "mean_stddev": 50.0 }
                        ]
                    }
                }
            }"#,
        )
        .unwrap();
        let pass2 = build_top_gear_combo_pass_with_meta(
            &parsed,
            &tg.meta,
            &[(Tag::T1, stage)],
            4,
            12,
            &empty,
        )
        .expect("expected combo with back + finger1");
        assert!(pass2.simc_body.contains("+=finger1=,id=1003"));
        assert!(!pass2.simc_body.contains("+=finger2=,id=1003"));
        assert!(pass2.simc_body.contains("+=back=,id=3001"));

        let pool = DroptimizerPool {
            candidates: vec![DropCandidate {
                id: 2002,
                name: "Equipped Trinket X".into(),
                slot: "trinket".into(),
                inventory_type: 12,
                item_subclass: 0,
                socket_count: 0,
                max_fixed_ilvl: None,
                source: "Test Raid".into(),
                boss: "Boss".into(),
            }],
            equipped_main_hand: None,
        };
        let dr = generate_simc_input_with_meta(
            &parsed,
            SimType::Droptimizer,
            Some(334),
            &empty,
            Some(&pool),
        )
        .unwrap();
        assert_eq!(dr.profileset_count, 1);
        assert!(!dr.simc_body.contains("+=trinket1=,id=2002"));
        assert!(dr.simc_body.contains("+=trinket2=,id=2002,ilevel=334"));
    }

    #[test]
    fn sim1_top_gear_pass1_and_pass2_enforce_2h_offhand_legality() {
        let mut item_meta = HashMap::new();
        item_meta.insert(
            700001,
            ItemMeta {
                inventory_type: 13,
                item_subclass: 7,
                ..Default::default()
            },
        );
        item_meta.insert(
            700002,
            ItemMeta {
                inventory_type: 13,
                item_subclass: 7,
                ..Default::default()
            },
        );
        item_meta.insert(
            700003,
            ItemMeta {
                inventory_type: 17,
                item_subclass: 8,
                ..Default::default()
            },
        );
        item_meta.insert(
            700004,
            ItemMeta {
                inventory_type: 26,
                item_subclass: 19,
                ..Default::default()
            },
        );
        item_meta.insert(
            700005,
            ItemMeta {
                inventory_type: 23,
                item_subclass: 0,
                ..Default::default()
            },
        );
        item_meta.insert(
            700006,
            ItemMeta {
                inventory_type: 17,
                item_subclass: 10,
                ..Default::default()
            },
        );
        item_meta.insert(
            700007,
            ItemMeta {
                inventory_type: 23,
                item_subclass: 0,
                ..Default::default()
            },
        );
        item_meta.insert(
            700008,
            ItemMeta {
                inventory_type: 5,
                item_subclass: 1,
                ..Default::default()
            },
        );

        let dk_dw = parse_simc_text(
            "deathknight=\"Arthas\"\nlevel=90\nspec=frost\n\
             main_hand=,id=700001,ilevel=330\n\
             off_hand=,id=700002,ilevel=330\n\
             # Frost 2H Greatsword (334)\n\
             # main_hand=,id=700003,ilevel=334\n",
        )
        .unwrap();
        let tg_dk = generate_simc_input_with_meta(&dk_dw, SimType::TopGear, None, &item_meta, None)
            .unwrap();
        assert_eq!(tg_dk.profileset_count, 1);
        assert!(
            tg_dk
                .simc_body
                .contains("+=main_hand=,id=700003,ilevel=334\n")
        );
        assert!(
            tg_dk
                .simc_body
                .contains("profileset.\"bag_main_hand_0_Frost_2H_Greatsword\"+=off_hand=empty\n")
        );

        let dk_2h = parse_simc_text(
            "deathknight=\"TwoHandDK\"\nlevel=90\nspec=frost\n\
             main_hand=,id=700003,ilevel=334\n\
             # Frost 1H OH (334)\n\
             # off_hand=,id=700002,ilevel=334\n",
        )
        .unwrap();
        let tg_dk_2h =
            generate_simc_input_with_meta(&dk_2h, SimType::TopGear, None, &item_meta, None)
                .unwrap();
        assert_eq!(tg_dk_2h.profileset_count, 0);

        let mage = parse_simc_text(
            "mage=\"Jaina\"\nlevel=90\nspec=arcane\n\
             chest=,id=700099,ilevel=320\n\
             main_hand=,id=700004,ilevel=320\n\
             off_hand=,id=700005,ilevel=320\n\
             # Caster Great Staff (334)\n\
             # main_hand=,id=700006,ilevel=334\n\
             # Caster Bag Offhand (334)\n\
             # off_hand=,id=700007,ilevel=334\n\
             # Caster Bag Chest (334)\n\
             # chest=,id=700008,ilevel=334\n",
        )
        .unwrap();
        let tg_mage =
            generate_simc_input_with_meta(&mage, SimType::TopGear, None, &item_meta, None).unwrap();
        assert_eq!(tg_mage.profileset_count, 3);
        assert!(
            tg_mage
                .simc_body
                .contains("profileset.\"bag_main_hand_0_Caster_Great_Staff\"+=off_hand=empty\n")
        );
        let stage = crate::simc_json::parse_stage(
            r#"{
                "version": "1210-01",
                "sim": {
                    "options": { "fight_style": "Patchwerk", "desired_targets": 1 },
                    "players": [{
                        "name": "Jaina",
                        "specialization": "Arcane Mage",
                        "collected_data": { "dps": { "mean": 100000.0, "mean_std_dev": 50.0 } }
                    }],
                    "profilesets": {
                        "results": [
                            { "name": "bag_main_hand_0_Caster_Great_Staff", "mean": 106000.0, "mean_stddev": 50.0 },
                            { "name": "bag_off_hand_1_Caster_Bag_Offhand", "mean": 103000.0, "mean_stddev": 50.0 },
                            { "name": "bag_chest_2_Caster_Bag_Chest", "mean": 102000.0, "mean_stddev": 50.0 }
                        ]
                    }
                }
            }"#,
        )
        .unwrap();
        let pass2 = build_top_gear_combo_pass_with_meta(
            &mage,
            &tg_mage.meta,
            &[(Tag::T1, stage)],
            4,
            12,
            &item_meta,
        )
        .expect("expected legal Pass 2 combos for Mage");
        assert_eq!(pass2.profileset_count, 2);
        assert!(!pass2.simc_body.contains("main_hand_off_hand"));
        assert!(
            pass2.simc_body.contains(
                "profileset.\"combo_1_main_hand_chest\"+=main_hand=,id=700006,ilevel=334\n"
            ) && pass2
                .simc_body
                .contains("profileset.\"combo_1_main_hand_chest\"+=off_hand=empty\n")
        );
        assert!(
            pass2.simc_body.contains(
                "profileset.\"combo_2_off_hand_chest\"+=off_hand=,id=700007,ilevel=334\n"
            ) && !pass2
                .simc_body
                .contains("profileset.\"combo_2_off_hand_chest\"+=off_hand=empty\n")
        );
    }

    #[test]
    fn f1_missing_raidbots_metadata_fails_closed_for_2h_offhand_and_unique_weapons() {
        let empty = HashMap::new();
        let mage_1h_oh = parse_simc_text(
            "mage=\"Jaina\"\nlevel=90\nspec=arcane\n\
             chest=,id=700099,ilevel=320\n\
             main_hand=,id=159137,ilevel=328\n\
             off_hand=,id=159667,ilevel=328\n\
             # Staff of the Lightning Serpent (334)\n\
             # main_hand=,id=159636,ilevel=334\n\
             # Vagabond's Torch (334)\n\
             # main_hand=,id=999123,ilevel=334\n\
             # Mystery Focus (334)\n\
             # off_hand=,id=999124,ilevel=334\n\
             # Arcane Robes (334)\n\
             # chest=,id=999125,ilevel=334\n",
        )
        .unwrap();
        let tg = generate_simc_input_with_meta(&mage_1h_oh, SimType::TopGear, None, &empty, None)
            .unwrap();
        let staff_ps = &tg.meta[0].name;
        let chest_ps = &tg.meta[1].name;
        assert!(
            tg.simc_body.contains("+=main_hand=,id=159636,ilevel=334\n")
                && tg
                    .simc_body
                    .contains(&format!("profileset.\"{staff_ps}\"+=off_hand=empty\n"))
        );
        assert!(!tg.simc_body.contains("id=999123"));
        assert!(!tg.simc_body.contains("id=999124"));
        assert!(tg.simc_body.contains("+=chest=,id=999125,ilevel=334\n"));

        let stage = crate::simc_json::parse_stage(&format!(
            r#"{{
                "version": "1210-01",
                "sim": {{
                    "options": {{ "fight_style": "Patchwerk", "desired_targets": 1 }},
                    "players": [{{
                        "name": "Jaina",
                        "specialization": "Arcane Mage",
                        "collected_data": {{ "dps": {{ "mean": 100000.0, "mean_std_dev": 50.0 }} }}
                    }}],
                    "profilesets": {{
                        "results": [
                            {{ "name": "{staff_ps}", "mean": 104000.0, "mean_stddev": 50.0 }},
                            {{ "name": "{chest_ps}", "mean": 102000.0, "mean_stddev": 50.0 }}
                        ]
                    }}
                }}
            }}"#
        ))
        .unwrap();
        let pass2 = build_top_gear_combo_pass_with_meta(
            &mage_1h_oh,
            &tg.meta,
            &[(Tag::T1, stage)],
            4,
            12,
            &empty,
        )
        .expect("expected Staff + Chest Pass 2 combo");
        assert!(
            pass2.simc_body.contains(
                "profileset.\"combo_1_main_hand_chest\"+=main_hand=,id=159636,ilevel=334\n"
            ) && pass2
                .simc_body
                .contains("profileset.\"combo_1_main_hand_chest\"+=off_hand=empty\n")
        );

        let mage_2h = parse_simc_text(
            "mage=\"StaffOnly\"\nlevel=90\nspec=frost\n\
             main_hand=,id=999200,ilevel=334\n\
             # Offhand Tome (334)\n\
             # off_hand=,id=999201,ilevel=334\n",
        )
        .unwrap();
        let tg_2h =
            generate_simc_input_with_meta(&mage_2h, SimType::TopGear, None, &empty, None).unwrap();
        assert_eq!(tg_2h.profileset_count, 0);

        let fury_no_meta = parse_simc_text(
            "warrior=\"Fury\"\nlevel=90\nspec=fury\n\
             main_hand=,id=268213,ilevel=328\n\
             off_hand=,id=268299,ilevel=328\n\
             # Maze-roa Bag Copy (334)\n\
             # off_hand=,id=268213,ilevel=334\n\
             # Cloak Upgrade (334)\n\
             # back=,id=999300,ilevel=334\n",
        )
        .unwrap();
        let tg_fury =
            generate_simc_input_with_meta(&fury_no_meta, SimType::TopGear, None, &empty, None)
                .unwrap();
        assert!(!tg_fury.simc_body.contains("+=off_hand=,id=268213"));
        assert!(tg_fury.simc_body.contains("+=back=,id=999300,ilevel=334\n"));

        let rogue_same_baseline = parse_simc_text(
            "rogue=\"Nemreaper\"\nlevel=90\nspec=subtlety\n\
             main_hand=,id=271099,ilevel=328\n\
             off_hand=,id=271099,ilevel=328\n\
             # Cloak Upgrade (334)\n\
             # back=,id=999301,ilevel=334\n",
        )
        .unwrap();
        let tg_rogue = generate_simc_input_with_meta(
            &rogue_same_baseline,
            SimType::TopGear,
            None,
            &empty,
            None,
        )
        .unwrap();
        assert!(
            tg_rogue
                .simc_body
                .contains("+=back=,id=999301,ilevel=334\n")
        );
    }

    #[test]
    fn sim2_demon_hunter_redirects_dungeon_slice_to_dungeon_route() {
        assert_eq!(
            normalize_stages_for_class("demonhunter", &[Tag::T1, Tag::Slice]),
            vec![Tag::T1, Tag::Route]
        );
        assert_eq!(
            normalize_stages_for_class("demonhunter", &[Tag::T1, Tag::Route, Tag::Slice]),
            vec![Tag::T1, Tag::Route]
        );
        assert_eq!(
            normalize_stages_for_class("rogue", &[Tag::T1, Tag::Slice]),
            vec![Tag::T1, Tag::Slice]
        );

        let inp = Path::new("in.simc");
        let out = Path::new("out.json");
        let rf = Path::new("route.simc");
        let dh_ds = build_stage_args(
            inp,
            Tag::Slice,
            Some(rf),
            out,
            SimType::QuickSim,
            "demonhunter",
        );
        assert!(dh_ds.contains(&"route.simc".to_string()));
        assert!(dh_ds.contains(&"iterations=200".to_string()));
        assert!(!dh_ds.contains(&"fight_style=DungeonSlice".to_string()));
        assert!(!dh_ds.iter().any(|a| a.contains("enable_dungeon_slice")));

        let dh_ds_no_file =
            build_stage_args(inp, Tag::Slice, None, out, SimType::TopGear, "demonhunter");
        assert!(dh_ds_no_file.contains(&"fight_style=DungeonRoute".to_string()));
        assert!(dh_ds_no_file.contains(&"target_error=0.3".to_string()));
        assert!(!dh_ds_no_file.contains(&"fight_style=DungeonSlice".to_string()));

        let rogue_ds = build_stage_args(inp, Tag::Slice, Some(rf), out, SimType::QuickSim, "rogue");
        assert!(rogue_ds.contains(&"fight_style=DungeonSlice".to_string()));
        assert!(!rogue_ds.iter().any(|a| a.contains("enable_dungeon_slice")));
    }

    #[test]
    fn n2_embellishment_none_does_not_consume_embellishment_cap() {
        let profile = r#"
rogue="Nemreaper"
level=90
spec=subtlety
head=,id=805001,ilevel=330,embellishment=arcanoweave_lining
wrist=,id=805002,ilevel=330,embellishment=none
back=,id=805003,ilevel=320
waist=,id=805004,ilevel=320
# Second Real Embellishment Cloak (334)
# back=,id=805010,ilevel=334,embellishment=darkmoon_sigil_hunt
# Explicit None Embellishment Belt (334)
# waist=,id=805011,ilevel=334,embellishment=none
"#;
        let parsed = parse_simc_text(profile).unwrap();
        let empty = HashMap::new();
        assert!(!parsed.equipped_items[1].has_active_embellishment());
        assert!(!parsed.bag_items[1].item.has_active_embellishment());

        let tg =
            generate_simc_input_with_meta(&parsed, SimType::TopGear, None, &empty, None).unwrap();
        assert_eq!(tg.profileset_count, 2);
        assert!(
            tg.simc_body
                .contains("+=back=,id=805010,ilevel=334,embellishment=darkmoon_sigil_hunt\n")
        );
        assert!(
            tg.simc_body
                .contains("+=waist=,id=805011,ilevel=334,embellishment=none\n")
        );

        let back_ps = &tg.meta[0].name;
        let waist_ps = &tg.meta[1].name;
        let stage = crate::simc_json::parse_stage(&format!(
            r#"{{
                "version": "1210-01",
                "sim": {{
                    "options": {{ "fight_style": "Patchwerk", "desired_targets": 1 }},
                    "players": [{{
                        "name": "Nemreaper",
                        "specialization": "Subtlety Rogue",
                        "collected_data": {{ "dps": {{ "mean": 100000.0, "mean_std_dev": 50.0 }} }}
                    }}],
                    "profilesets": {{
                        "results": [
                            {{ "name": "{back_ps}", "mean": 103000.0, "mean_stddev": 50.0 }},
                            {{ "name": "{waist_ps}", "mean": 101500.0, "mean_stddev": 50.0 }}
                        ]
                    }}
                }}
            }}"#
        ))
        .unwrap();
        let pass2 = build_top_gear_combo_pass_with_meta(
            &parsed,
            &tg.meta,
            &[(Tag::T1, stage)],
            4,
            12,
            &empty,
        )
        .expect("expected Pass 2 combo when embellishment=none is ignored");
        assert_eq!(pass2.profileset_count, 1);
        assert!(pass2.simc_body.contains("+=back=,id=805010"));
        assert!(pass2.simc_body.contains("+=waist=,id=805011"));
    }

    #[test]
    fn sim4_preserves_embellishment_and_enforces_max_two_cap_in_top_gear() {
        let valid = parse_validated_item_line(
            "wrist=,id=251100,bonus_id=12854,embellishment=arcanoweave_lining,ilevel=334",
        )
        .unwrap();
        assert_eq!(valid.embellishment.as_deref(), Some("arcanoweave_lining"));
        assert!(
            valid
                .to_simc_line()
                .contains(",embellishment=arcanoweave_lining")
        );
        assert_eq!(
            valid.to_item_spec().embellishment.as_deref(),
            Some("arcanoweave_lining")
        );

        let bad_emb =
            parse_validated_item_line("wrist=,id=251100,embellishment=UPPER_BAD!$,ilevel=334")
                .unwrap();
        assert_eq!(bad_emb.embellishment, None);

        let empty = HashMap::new();
        let profile = r#"
rogue="Nemreaper"
level=90
spec=subtlety
head=,id=800001,ilevel=330,embellishment=arcanoweave_lining
wrist=,id=800002,ilevel=330,embellishment=stabilizing_gemstone_bandolier
back=,id=800003,ilevel=320
# Third Embellishment Cloak (334)
# back=,id=800004,ilevel=334,embellishment=darkmoon_sigil_hunt
# Better Embellished Helm (341)
# head=,id=800005,ilevel=341,embellishment=prismatic_focusing_iris
"#;
        let parsed = parse_simc_text(profile).unwrap();
        assert!(
            parsed
                .render_simc()
                .contains(",embellishment=arcanoweave_lining")
        );
        let tg =
            generate_simc_input_with_meta(&parsed, SimType::TopGear, None, &empty, None).unwrap();
        assert!(!tg.simc_body.contains("id=800004"));
        assert!(
            tg.simc_body
                .contains("+=head=,id=800005,ilevel=341,embellishment=prismatic_focusing_iris\n")
        );

        let p2_profile = r#"
rogue="Nemreaper"
level=90
spec=subtlety
head=,id=800001,ilevel=330,embellishment=arcanoweave_lining
back=,id=800003,ilevel=320
waist=,id=800006,ilevel=320
feet=,id=800007,ilevel=320
# Emb Cloak (334)
# back=,id=800010,ilevel=334,embellishment=darkmoon_sigil_hunt
# Emb Belt (334)
# waist=,id=800011,ilevel=334,embellishment=stabilizing_gemstone_bandolier
# Plain Boots (334)
# feet=,id=800012,ilevel=334
"#;
        let p2_parsed = parse_simc_text(p2_profile).unwrap();
        let p1 = generate_simc_input_with_meta(&p2_parsed, SimType::TopGear, None, &empty, None)
            .unwrap();
        assert_eq!(p1.profileset_count, 3);
        let stage = crate::simc_json::parse_stage(
            r#"{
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
                            { "name": "bag_back_0_Emb_Cloak", "mean": 103000.0, "mean_stddev": 50.0 },
                            { "name": "bag_waist_1_Emb_Belt", "mean": 102000.0, "mean_stddev": 50.0 },
                            { "name": "bag_feet_2_Plain_Boots", "mean": 101000.0, "mean_stddev": 50.0 }
                        ]
                    }
                }
            }"#,
        )
        .unwrap();
        let pass2 = build_top_gear_combo_pass_with_meta(
            &p2_parsed,
            &p1.meta,
            &[(Tag::T1, stage)],
            4,
            12,
            &empty,
        )
        .expect("expected legal 2-embellishment combos");
        assert_eq!(pass2.profileset_count, 2);
        assert!(!pass2.simc_body.contains("back_waist"));
        assert!(pass2.simc_body.contains("combo_1_back_feet"));
        assert!(pass2.simc_body.contains("combo_2_waist_feet"));
    }

    #[test]
    fn sim5_blocks_unique_equipped_weapons_across_hands_and_allows_non_unique_dw() {
        let mut item_meta = HashMap::new();
        item_meta.insert(
            268213,
            ItemMeta {
                inventory_type: 17,
                item_subclass: 1,
                unique_equipped: true,
                item_limit: None,
            },
        );
        item_meta.insert(
            268299,
            ItemMeta {
                inventory_type: 17,
                item_subclass: 8,
                unique_equipped: false,
                item_limit: None,
            },
        );
        item_meta.insert(
            271093,
            ItemMeta {
                inventory_type: 13,
                item_subclass: 15,
                unique_equipped: true,
                item_limit: None,
            },
        );
        item_meta.insert(
            271099,
            ItemMeta {
                inventory_type: 13,
                item_subclass: 15,
                unique_equipped: false,
                item_limit: None,
            },
        );

        let fury = parse_simc_text(
            "warrior=\"Fury\"\nlevel=90\nspec=fury\n\
             main_hand=,id=268213,ilevel=328\n\
             off_hand=,id=268299,ilevel=328\n\
             # Maze-roa Bag Copy (334)\n\
             # off_hand=,id=268213,ilevel=334\n\
             # Plain 2H Bag Copy (334)\n\
             # main_hand=,id=268299,ilevel=334\n",
        )
        .unwrap();
        let fury_pool = DroptimizerPool {
            candidates: vec![
                DropCandidate {
                    id: 268213,
                    name: "Maze-roa, Warlord's Fury".into(),
                    slot: "weapon".into(),
                    inventory_type: 17,
                    item_subclass: 1,
                    socket_count: 0,
                    max_fixed_ilvl: None,
                    source: "Test Raid".into(),
                    boss: "Boss".into(),
                },
                DropCandidate {
                    id: 268299,
                    name: "Plain 2H Greatsword".into(),
                    slot: "weapon".into(),
                    inventory_type: 17,
                    item_subclass: 8,
                    socket_count: 0,
                    max_fixed_ilvl: None,
                    source: "Test Raid".into(),
                    boss: "Boss".into(),
                },
            ],
            equipped_main_hand: Some((17, 1)),
        };
        let dr_fury = generate_simc_input_with_meta(
            &fury,
            SimType::Droptimizer,
            Some(334),
            &item_meta,
            Some(&fury_pool),
        )
        .unwrap();
        assert!(
            dr_fury
                .simc_body
                .contains("+=main_hand=,id=268213,ilevel=334")
        );
        assert!(!dr_fury.simc_body.contains("+=off_hand=,id=268213"));
        assert!(
            dr_fury
                .simc_body
                .contains("+=main_hand=,id=268299,ilevel=334")
        );
        assert!(
            dr_fury
                .simc_body
                .contains("+=off_hand=,id=268299,ilevel=334")
        );

        let tg_fury =
            generate_simc_input_with_meta(&fury, SimType::TopGear, None, &item_meta, None).unwrap();
        assert!(!tg_fury.simc_body.contains("+=off_hand=,id=268213"));
        assert!(
            tg_fury
                .simc_body
                .contains("+=main_hand=,id=268299,ilevel=334")
        );

        let sub = parse_simc_text(
            "rogue=\"Nemreaper\"\nlevel=90\nspec=subtlety\n\
             main_hand=,id=271093,ilevel=328\n\
             off_hand=,id=271099,ilevel=328\n",
        )
        .unwrap();
        let sub_pool = DroptimizerPool {
            candidates: vec![
                DropCandidate {
                    id: 271093,
                    name: "Zatha'tek, Breath of Corruption".into(),
                    slot: "weapon".into(),
                    inventory_type: 13,
                    item_subclass: 15,
                    socket_count: 0,
                    max_fixed_ilvl: None,
                    source: "Test Raid".into(),
                    boss: "Boss".into(),
                },
                DropCandidate {
                    id: 271099,
                    name: "Plain Dagger".into(),
                    slot: "weapon".into(),
                    inventory_type: 13,
                    item_subclass: 15,
                    socket_count: 0,
                    max_fixed_ilvl: None,
                    source: "Test Raid".into(),
                    boss: "Boss".into(),
                },
            ],
            equipped_main_hand: Some((13, 15)),
        };
        let dr_sub = generate_simc_input_with_meta(
            &sub,
            SimType::Droptimizer,
            Some(334),
            &item_meta,
            Some(&sub_pool),
        )
        .unwrap();
        assert!(
            dr_sub
                .simc_body
                .contains("+=main_hand=,id=271093,ilevel=334")
        );
        assert!(!dr_sub.simc_body.contains("+=off_hand=,id=271093"));
        assert!(
            dr_sub
                .simc_body
                .contains("+=main_hand=,id=271099,ilevel=334")
        );
        assert!(
            dr_sub
                .simc_body
                .contains("+=off_hand=,id=271099,ilevel=334")
        );
    }

    #[test]
    fn sim11_blocks_item_limit_category_704_plume_trinkets_across_droptimizer_and_top_gear() {
        let mut item_meta = HashMap::new();
        let plume_limit = Some(ItemLimit {
            category: 704,
            quantity: 1,
        });
        item_meta.insert(
            249806,
            ItemMeta {
                inventory_type: 12,
                item_subclass: 0,
                unique_equipped: false,
                item_limit: plume_limit,
            },
        );
        item_meta.insert(
            260235,
            ItemMeta {
                inventory_type: 12,
                item_subclass: 0,
                unique_equipped: false,
                item_limit: plume_limit,
            },
        );

        let rogue = parse_simc_text(
            "rogue=\"Nemreaper\"\nlevel=90\nspec=subtlety\n\
             trinket1=,id=249806,ilevel=328\n\
             trinket2=,id=900001,ilevel=320\n\
             # Umbral Plume (334)\n\
             # trinket1=,id=260235,ilevel=334\n",
        )
        .unwrap();
        let pool = DroptimizerPool {
            candidates: vec![
                DropCandidate {
                    id: 249806,
                    name: "Radiant Plume".into(),
                    slot: "trinket".into(),
                    inventory_type: 12,
                    item_subclass: 0,
                    socket_count: 0,
                    max_fixed_ilvl: None,
                    source: "Test Raid".into(),
                    boss: "Boss".into(),
                },
                DropCandidate {
                    id: 260235,
                    name: "Umbral Plume".into(),
                    slot: "trinket".into(),
                    inventory_type: 12,
                    item_subclass: 0,
                    socket_count: 0,
                    max_fixed_ilvl: None,
                    source: "Test Raid".into(),
                    boss: "Boss".into(),
                },
            ],
            equipped_main_hand: None,
        };
        let dr = generate_simc_input_with_meta(
            &rogue,
            SimType::Droptimizer,
            Some(334),
            &item_meta,
            Some(&pool),
        )
        .unwrap();
        assert!(dr.simc_body.contains("+=trinket1=,id=260235,ilevel=334"));
        assert!(!dr.simc_body.contains("+=trinket2=,id=260235"));

        let tg = generate_simc_input_with_meta(&rogue, SimType::TopGear, None, &item_meta, None)
            .unwrap();
        assert!(tg.simc_body.contains("+=trinket1=,id=260235,ilevel=334"));
        assert!(!tg.simc_body.contains("+=trinket2=,id=260235"));

        let rogue2 = parse_simc_text(
            "rogue=\"Nemreaper\"\nlevel=90\nspec=subtlety\n\
             trinket1=,id=900001,ilevel=320\n\
             trinket2=,id=900002,ilevel=320\n\
             back=,id=900003,ilevel=320\n\
             # Radiant Plume (334)\n\
             # trinket1=,id=249806,ilevel=334\n\
             # Umbral Plume (334)\n\
             # trinket2=,id=260235,ilevel=334\n\
             # Cloak Upgrade (334)\n\
             # back=,id=900004,ilevel=334\n",
        )
        .unwrap();
        let tg2 = generate_simc_input_with_meta(&rogue2, SimType::TopGear, None, &item_meta, None)
            .unwrap();
        let stage = crate::simc_json::parse_stage(
            r#"{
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
                            { "name": "bag_trinket1_0_Radiant_Plume", "mean": 105000.0, "mean_stddev": 50.0 },
                            { "name": "bag_trinket2_1_Umbral_Plume", "mean": 104000.0, "mean_stddev": 50.0 },
                            { "name": "bag_back_2_Cloak_Upgrade", "mean": 102000.0, "mean_stddev": 50.0 }
                        ]
                    }
                }
            }"#,
        )
        .unwrap();
        let pass2 = build_top_gear_combo_pass_with_meta(
            &rogue2,
            &tg2.meta,
            &[(Tag::T1, stage)],
            4,
            12,
            &item_meta,
        )
        .expect("expected legal combos without dual Plumes");
        assert_eq!(pass2.profileset_count, 2);
        assert!(!pass2.simc_body.contains("trinket1_trinket2"));
    }

    #[test]
    fn sim13_preserves_gems_on_socketable_slots_same_item_upgrade_and_gems_fallback() {
        let profile = r#"
rogue="Nemreaper"
level=90
spec=subtlety
head=,id=200001,gem_id=240983,ilevel=330
wrist=,id=200002,gem_id=240983,ilevel=330
waist=,id=200003,gems=150crit,ilevel=330
neck=,id=268265,gem_id=240983/240984,ilevel=328
"#;
        let parsed = parse_simc_text(profile).unwrap();
        let empty = HashMap::new();
        let pool = DroptimizerPool {
            candidates: vec![
                DropCandidate {
                    id: 310001,
                    name: "Drop Helm".into(),
                    slot: "head".into(),
                    inventory_type: 1,
                    item_subclass: 2,
                    socket_count: 0,
                    max_fixed_ilvl: None,
                    source: "Test Raid".into(),
                    boss: "Boss".into(),
                },
                DropCandidate {
                    id: 310002,
                    name: "Drop Wrist".into(),
                    slot: "wrist".into(),
                    inventory_type: 9,
                    item_subclass: 2,
                    socket_count: 0,
                    max_fixed_ilvl: None,
                    source: "Test Raid".into(),
                    boss: "Boss".into(),
                },
                DropCandidate {
                    id: 310003,
                    name: "Drop Belt".into(),
                    slot: "waist".into(),
                    inventory_type: 6,
                    item_subclass: 2,
                    socket_count: 0,
                    max_fixed_ilvl: None,
                    source: "Test Raid".into(),
                    boss: "Boss".into(),
                },
                DropCandidate {
                    id: 268265,
                    name: "Aqirbane Reliquary".into(),
                    slot: "neck".into(),
                    inventory_type: 2,
                    item_subclass: 0,
                    socket_count: 1,
                    max_fixed_ilvl: None,
                    source: "Test Raid".into(),
                    boss: "Boss".into(),
                },
            ],
            equipped_main_hand: None,
        };
        let dr = generate_simc_input_with_meta(
            &parsed,
            SimType::Droptimizer,
            Some(334),
            &empty,
            Some(&pool),
        )
        .unwrap();
        assert!(
            dr.simc_body
                .contains("+=head=,id=310001,ilevel=334,gem_id=240983\n")
        );
        assert!(
            dr.simc_body
                .contains("+=wrist=,id=310002,ilevel=334,gem_id=240983\n")
        );
        assert!(
            dr.simc_body
                .contains("+=waist=,id=310003,ilevel=334,gems=150crit\n")
        );
        assert!(
            dr.simc_body
                .contains("+=neck=,id=268265,ilevel=334,gem_id=240983/240984\n")
        );
    }

    #[test]
    fn sim18_build_top_gear_combo_pass_bounds_large_max_slots_without_exponential_blowup() {
        let slots = [
            "head", "neck", "shoulder", "back", "chest", "wrist", "hands", "waist", "legs", "feet",
            "finger1", "trinket1",
        ];
        let mut prof = String::from("rogue=\"Nemreaper\"\nlevel=90\nspec=subtlety\n");
        for (i, s) in slots.iter().enumerate() {
            prof.push_str(&format!("{s}=,id={},ilevel=320\n", 1000 + i));
        }
        for (i, s) in slots.iter().enumerate() {
            prof.push_str(&format!(
                "# BagItem{i} (334)\n# {s}=,id={},ilevel=334\n",
                2000 + i
            ));
        }
        let parsed = parse_simc_text(&prof).unwrap();
        let empty = HashMap::new();
        let pass1 =
            generate_simc_input_with_meta(&parsed, SimType::TopGear, None, &empty, None).unwrap();
        let results: Vec<String> = pass1
            .meta
            .iter()
            .enumerate()
            .map(|(i, m)| {
                format!(
                    r#"{{"name":"{}","mean":{},"mean_stddev":50.0}}"#,
                    m.name,
                    105000.0 - (i as f64) * 100.0
                )
            })
            .collect();
        let json = format!(
            r#"{{
                "version": "1210-01",
                "sim": {{
                    "options": {{ "fight_style": "Patchwerk", "desired_targets": 1 }},
                    "players": [{{
                        "name": "Nemreaper",
                        "specialization": "Subtlety Rogue",
                        "collected_data": {{ "dps": {{ "mean": 100000.0, "mean_std_dev": 50.0 }} }}
                    }}],
                    "profilesets": {{ "results": [{}] }}
                }}
            }}"#,
            results.join(",")
        );
        let stage = crate::simc_json::parse_stage(&json).unwrap();
        let pass2 = build_top_gear_combo_pass_with_meta(
            &parsed,
            &pass1.meta,
            &[(Tag::T1, stage)],
            20,
            10,
            &empty,
        )
        .expect("expected bounded Pass 2 output");
        assert_eq!(pass2.profileset_count, 10);
    }

    #[test]
    fn b1_stage_args_use_explicit_input_option_for_paths_with_spaces_unicode_and_equals() {
        let input = Path::new(r"C:\Users\José A=B\My Sims\run_1.simc");
        let route = Path::new(r"C:\Users\José A=B\My Sims\route=m+.simc");
        let out = Path::new(r"C:\Users\José A=B\My Sims\out_rt.json");
        let args = build_stage_args(
            input,
            Tag::Route,
            Some(route),
            out,
            SimType::QuickSim,
            "rogue",
        );
        assert_eq!(args[0], format!("input={}", input.to_string_lossy()));
        assert!(
            args.iter()
                .any(|a| a == &format!("input={}", route.to_string_lossy()))
        );
        assert!(
            args.iter()
                .any(|a| a == &format!("json2={}", out.to_string_lossy()))
        );
    }

    #[test]
    fn p1_11_build_stage_args_passes_progressbar_type_1() {
        let inp = Path::new("in.simc");
        let out = Path::new("out.json");
        let args = build_stage_args(inp, Tag::T1, None, out, SimType::TopGear, "rogue");
        assert!(
            args.iter().any(|a| a == "progressbar_type=1"),
            "build_stage_args must pass progressbar_type=1 for live log output"
        );
    }

    #[test]
    fn wp_f6_dn1_vault_sim_fails_closed_on_missing_meta_and_enforces_top_gear_legality() {
        use crate::simc_profile::{ItemLimit, parse_simc_text};

        let simc = r#"
mage="Frosty"
level=90
spec=frost
main_hand=,id=1001,ilevel=321
trinket1=,id=1002,ilevel=321
trinket2=,id=1003,ilevel=321
head=,id=1004,ilevel=321,embellishment=arcanoweave_lining
wrist=,id=1005,ilevel=321,embellishment=arcanoweave_lining
chest=,id=1006,ilevel=321

### Weekly Reward Choices
# Vault Off-Hand While 2H Equipped (334)
# off_hand=,id=2001,ilevel=334
# Vault Missing Metadata Helm (334)
# head=,id=2002,ilevel=334
# Vault 3rd Embellished Chest (334)
# chest=,id=2003,ilevel=334,embellishment=darkmoon_sigil
# Vault Legal Chest (334)
# chest=,id=2004,ilevel=334
### End of Weekly Reward Choices
"#;
        let parsed = parse_simc_text(simc).unwrap();
        let mut item_meta = HashMap::new();
        // Equipped main_hand is a 2H staff (inv=17, sub=10)
        item_meta.insert(
            1001,
            ItemMeta {
                inventory_type: 17,
                item_subclass: 10,
                unique_equipped: false,
                item_limit: None,
            },
        );
        // Vault off-hand (inv=23) -> illegal while 2H staff is equipped!
        item_meta.insert(
            2001,
            ItemMeta {
                inventory_type: 23,
                item_subclass: 0,
                unique_equipped: false,
                item_limit: None,
            },
        );
        // 2002 intentionally omitted from item_meta -> MUST fail closed into skipped_choices!
        // 2003 is a 3rd embellished chest -> violates max-2 embellishment cap!
        item_meta.insert(
            2003,
            ItemMeta {
                inventory_type: 5,
                item_subclass: 1,
                unique_equipped: false,
                item_limit: Some(ItemLimit {
                    category: 512,
                    quantity: 2,
                }),
            },
        );
        // 2004 is a legal non-embellished chest
        item_meta.insert(
            2004,
            ItemMeta {
                inventory_type: 5,
                item_subclass: 1,
                unique_equipped: false,
                item_limit: None,
            },
        );

        let generated = generate_vault_sim_input(&parsed, &parsed.vault_items, &item_meta);
        assert_eq!(
            generated.profileset_count, 1,
            "only legal chest 2004 may emit"
        );
        assert!(generated.simc_body.contains("id=2004"));
        assert!(!generated.simc_body.contains("id=2001"));
        assert!(!generated.simc_body.contains("id=2002"));
        assert!(!generated.simc_body.contains("id=2003"));

        // DN1: ALL 3 rejected/uncached choices must appear in skipped_choices.
        let skipped_ids: Vec<u32> = generated
            .skipped_choices
            .iter()
            .map(|s| s.item_id)
            .collect();
        assert_eq!(skipped_ids, vec![2001, 2002, 2003]);
    }

    #[test]
    fn wp_f7_crest_sim_caps_at_16_combat_slots_swaps_bonus_id_and_preserves_enchants_gems() {
        use crate::simc_profile::parse_simc_text;
        use crate::weekly_plan::UpgradeCatalog;

        let bonuses_json = r#"{
            "12841": { "id": 12841, "upgrade": { "group": 617, "level": 1, "max": 6, "name": "Hero", "fullName": "Hero 1/6", "bonusId": 12841, "itemLevel": 305, "seasonId": 37 } },
            "12842": { "id": 12842, "upgrade": { "group": 617, "level": 2, "max": 6, "name": "Hero", "fullName": "Hero 2/6", "bonusId": 12842, "itemLevel": 308, "seasonId": 37, "currency": { "id": 3445, "amount": 20, "name": "Hero Mistcrest" } } },
            "12846": { "id": 12846, "upgrade": { "group": 617, "level": 6, "max": 6, "name": "Hero", "fullName": "Hero 6/6", "bonusId": 12846, "itemLevel": 321, "seasonId": 37, "currency": { "id": 3445, "amount": 20, "name": "Hero Mistcrest" } } }
        }"#;
        let cat = UpgradeCatalog::from_json_str(bonuses_json).unwrap();
        let simc = r#"
rogue="Nemreaper"
level=90
spec=subtlety
head=,id=101,bonus_id=6652/12841,enchant_id=7967,gem_id=240900,crafted_stats=32/36,ilevel=305,embellishment=arcanoweave_lining
neck=,id=102,bonus_id=12846,ilevel=321
back=,id=103,bonus_id=9999,ilevel=321
shirt=,id=104,bonus_id=12841,ilevel=305
tabard=,id=105,bonus_id=12841,ilevel=305
"#;
        let parsed = parse_simc_text(simc).unwrap();
        let generated = generate_crest_sim_input(&parsed, &cat);
        assert_eq!(generated.profileset_count, 1);
        assert!(generated.profileset_count <= 16);
        assert_eq!(generated.candidates[0].slot, "head");
        assert_eq!(generated.candidates[0].cost, 20);
        assert_eq!(generated.candidates[0].currency_id, 3445);
        assert!(generated.simc_body.contains("bonus_id=6652/12842"));
        assert!(generated.simc_body.contains("enchant_id=7967"));
        assert!(generated.simc_body.contains("gem_id=240900"));
        assert!(generated.simc_body.contains("crafted_stats=32/36"));
        assert!(generated.simc_body.contains("ilevel=308"));
        assert!(
            generated
                .simc_body
                .contains("embellishment=arcanoweave_lining")
        );
        assert!(!generated.simc_body.contains("+=shirt="));
        assert!(!generated.simc_body.contains("+=tabard="));
        assert!(
            generated
                .candidates
                .iter()
                .all(|c| c.slot != "shirt" && c.slot != "tabard")
        );
    }
}
