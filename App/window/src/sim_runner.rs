//! Zero-CLI `/simc` parser, profileset generator (Top Gear, Droptimizer, Quick Sim, Stat Weights),
//! and asynchronous local SimulationCraft runner with clean cancellation and zero-orphan Drop.
use crate::engine_mgr::{atomic_replace_file, copy, write_atomic_bytes};
use engine::json_scan::Scanner;
use engine::simc_input::{self, ItemSpec};
use engine::simc_json::Tag;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// WoW class metadata matching SimulationCraft class tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WowClass {
    pub token: &'static str,
    pub display: &'static str,
    pub class_id: u32,
    pub armor_subclass: u32, // 1=Cloth, 2=Leather, 3=Mail, 4=Plate
}

pub const WOW_CLASSES: [WowClass; 13] = [
    WowClass { token: "deathknight", display: "Death Knight", class_id: 6, armor_subclass: 4 },
    WowClass { token: "demonhunter", display: "Demon Hunter", class_id: 12, armor_subclass: 2 },
    WowClass { token: "druid", display: "Druid", class_id: 11, armor_subclass: 2 },
    WowClass { token: "evoker", display: "Evoker", class_id: 13, armor_subclass: 3 },
    WowClass { token: "hunter", display: "Hunter", class_id: 3, armor_subclass: 3 },
    WowClass { token: "mage", display: "Mage", class_id: 8, armor_subclass: 1 },
    WowClass { token: "monk", display: "Monk", class_id: 10, armor_subclass: 2 },
    WowClass { token: "paladin", display: "Paladin", class_id: 2, armor_subclass: 4 },
    WowClass { token: "priest", display: "Priest", class_id: 5, armor_subclass: 1 },
    WowClass { token: "rogue", display: "Rogue", class_id: 4, armor_subclass: 2 },
    WowClass { token: "shaman", display: "Shaman", class_id: 7, armor_subclass: 3 },
    WowClass { token: "warlock", display: "Warlock", class_id: 9, armor_subclass: 1 },
    WowClass { token: "warrior", display: "Warrior", class_id: 1, armor_subclass: 4 },
];

pub fn lookup_class(token: &str) -> Option<WowClass> {
    let t = token.trim().to_ascii_lowercase().replace([' ', '_'], "");
    WOW_CLASSES.iter().copied().find(|c| c.token == t)
}

/// Strictly validated item parsed from a `/simc` equipped or commented bag line.
/// Only allowlisted numeric/token attributes are retained; raw text is never forwarded to `simc`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedItem {
    pub slot: String,
    pub id: u32,
    pub bonus_ids: Vec<u32>,
    pub enchant_id: Option<u32>,
    pub enchant: Option<String>,
    pub gem_ids: Vec<u32>,
    pub gems: Option<String>,
    pub ilevel: Option<u32>,
    pub crafted_stats: Vec<u32>,
    pub crafting_quality: Option<u32>,
    pub drop_level: Option<u32>,
    pub context: Option<u32>,
    pub content_tuning: Option<u32>,
    pub redirected_base_stats: Option<u32>,
    pub embellishment: Option<String>,
}

impl ValidatedItem {
    /// Regenerates the canonical SimC value after `<slot>=` strictly from typed fields.
    pub fn to_simc_value(&self) -> String {
        let mut out = format!(",id={}", self.id);
        if !self.bonus_ids.is_empty() {
            out.push_str(",bonus_id=");
            out.push_str(&join_u32(&self.bonus_ids));
        }
        if let Some(v) = self.enchant_id {
            out.push_str(&format!(",enchant_id={v}"));
        }
        if let Some(ref v) = self.enchant {
            out.push_str(&format!(",enchant={v}"));
        }
        if !self.gem_ids.is_empty() {
            out.push_str(",gem_id=");
            out.push_str(&join_u32(&self.gem_ids));
        }
        if let Some(ref v) = self.gems {
            out.push_str(&format!(",gems={v}"));
        }
        if let Some(v) = self.ilevel {
            out.push_str(&format!(",ilevel={v}"));
        }
        if !self.crafted_stats.is_empty() {
            out.push_str(",crafted_stats=");
            out.push_str(&join_u32(&self.crafted_stats));
        }
        if let Some(v) = self.crafting_quality {
            out.push_str(&format!(",crafting_quality={v}"));
        }
        if let Some(v) = self.drop_level {
            out.push_str(&format!(",drop_level={v}"));
        }
        if let Some(v) = self.context {
            out.push_str(&format!(",context={v}"));
        }
        if let Some(v) = self.content_tuning {
            out.push_str(&format!(",content_tuning={v}"));
        }
        if let Some(v) = self.redirected_base_stats {
            out.push_str(&format!(",redirected_base_stats={v}"));
        }
        if let Some(ref v) = self.embellishment {
            out.push_str(&format!(",embellishment={v}"));
        }
        out
    }

    pub fn to_simc_line(&self) -> String {
        format!("{}={}", self.slot, self.to_simc_value())
    }

    /// Returns `true` when this item carries an active embellishment (ignoring explicit `none`).
    pub fn has_active_embellishment(&self) -> bool {
        self.embellishment
            .as_deref()
            .is_some_and(|e| !e.eq_ignore_ascii_case("none"))
    }

    pub fn to_item_spec(&self) -> ItemSpec {
        ItemSpec {
            slot: self.slot.clone(),
            id: self.id,
            bonus_ids: self.bonus_ids.clone(),
            ilevel: self.ilevel,
            enchant: self.enchant_id,
            gems: self.gem_ids.clone(),
            crafted_stats: self.crafted_stats.clone(),
            embellishment: self.embellishment.clone(),
            raw: self.to_simc_value(),
        }
    }
}

fn join_u32(vals: &[u32]) -> String {
    vals.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join("/")
}

fn is_profile_slot(slot: &str) -> bool {
    simc_input::is_slot(slot) || matches!(slot, "shirt" | "tabard")
}

fn parse_u32_slash_list(raw: &str) -> Option<Vec<u32>> {
    if raw.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for seg in raw.split(['/', ':']) {
        if seg.is_empty() {
            return None;
        }
        out.push(seg.parse::<u32>().ok()?);
    }
    Some(out)
}

fn has_forbidden_simc_chars(s: &str) -> bool {
    s.contains("$(")
        || s.contains("${")
        || s.contains('\0')
        || s.contains('"')
        || s.contains('\\')
        || s.chars().any(|c| c.is_control())
}

/// Validates a WoW talent export string (strict ASCII base64/URL-safe token, no whitespace).
pub fn is_valid_talent_string(s: &str) -> bool {
    (1..=256).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-'))
        && !s.contains("..")
}

/// Strictly parses one `/simc` gear slot line into a typed `ValidatedItem`.
/// Strips any optional leading item-name token before the first comma and trims whitespace around
/// commas, while rejecting whitespace-smuggled attribute tokens, `$(...)` expansions, path
/// characters, and dropping any non-allowlisted attribute keys.
pub fn parse_validated_item_line(line: &str) -> Option<ValidatedItem> {
    let trimmed = line.trim();
    if trimmed.is_empty() || has_forbidden_simc_chars(trimmed) {
        return None;
    }
    let (raw_slot, rest) = trimmed.split_once('=')?;
    let raw_slot = raw_slot.trim();
    if raw_slot.chars().any(char::is_whitespace) {
        return None;
    }
    let slot = simc_input::norm_slot(&raw_slot.to_ascii_lowercase());
    if !is_profile_slot(&slot) || rest.trim().is_empty() {
        return None;
    }
    let mut id: u32 = 0;
    let mut bonus_ids = Vec::new();
    let mut enchant_id = None;
    let mut enchant = None;
    let mut gem_ids = Vec::new();
    let mut gems = None;
    let mut ilevel = None;
    let mut crafted_stats = Vec::new();
    let mut crafting_quality = None;
    let mut drop_level = None;
    let mut context = None;
    let mut content_tuning = None;
    let mut redirected_base_stats = None;
    let mut embellishment = None;

    for (idx, raw_part) in rest.split(',').enumerate() {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((k, v)) = part.split_once('=') else {
            // Position 0 may be an optional item name token before the first comma (e.g.
            // `neck=Item Name,id=251142,...`). Reject any later segment containing whitespace.
            if idx == 0 {
                continue;
            }
            if part.chars().any(char::is_whitespace) {
                return None;
            }
            continue;
        };
        if k.chars().any(char::is_whitespace) || v.chars().any(char::is_whitespace) {
            return None;
        }
        if v.is_empty() {
            continue;
        }
        match k.to_ascii_lowercase().as_str() {
            "id" => id = v.parse::<u32>().ok()?,
            "bonus_id" => bonus_ids = parse_u32_slash_list(v)?,
            "enchant_id" => enchant_id = Some(v.parse::<u32>().ok()?),
            "gem_id" => gem_ids = parse_u32_slash_list(v)?,
            "ilevel" => ilevel = Some(v.parse::<u32>().ok()?),
            "crafted_stats" => crafted_stats = parse_u32_slash_list(v)?,
            "crafting_quality" => crafting_quality = Some(v.parse::<u32>().ok()?),
            "drop_level" => drop_level = Some(v.parse::<u32>().ok()?),
            "context" => context = Some(v.parse::<u32>().ok()?),
            "content_tuning" => content_tuning = Some(v.parse::<u32>().ok()?),
            "redirected_base_stats" => redirected_base_stats = Some(v.parse::<u32>().ok()?),
            "embellishment" => {
                if (1..=64).contains(&v.len())
                    && v.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-')
                    })
                    && !v.contains("..")
                {
                    embellishment = Some(v.to_string());
                }
            }
            "enchant" => {
                if (1..=64).contains(&v.len())
                    && v.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+'))
                {
                    enchant = Some(v.to_string());
                }
            }
            "gems"
                if (1..=128).contains(&v.len())
                    && v.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+' | b'/' | b':')
                    })
                    && !v.contains("..") =>
            {
                gems = Some(v.to_string());
            }
            _ => {}
        }
    }
    if id == 0 {
        return None;
    }
    Some(ValidatedItem {
        slot,
        id,
        bonus_ids,
        enchant_id,
        enchant,
        gem_ids,
        gems,
        ilevel,
        crafted_stats,
        crafting_quality,
        drop_level,
        context,
        content_tuning,
        redirected_base_stats,
        embellishment,
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct BagItem {
    pub name: Option<String>,
    pub ilevel: Option<u32>,
    pub item: ValidatedItem,
    pub spec: ItemSpec,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ParsedSimc {
    pub class_token: String,
    pub class_display: String,
    pub class_id: u32,
    pub armor_subclass: u32,
    pub character_name: String,
    pub spec: String,
    pub level: Option<u32>,
    pub race: Option<String>,
    pub region: Option<String>,
    pub server: Option<String>,
    pub role: Option<String>,
    pub talents: Option<String>,
    pub professions: Option<String>,
    pub renown: Option<u32>,
    pub position: Option<String>,
    pub omnium_talents: Option<String>,
    pub avg_ilvl: Option<u32>,
    pub equipped_count: usize,
    pub equipped_items: Vec<ValidatedItem>,
    pub bag_items: Vec<BagItem>,
}

impl ParsedSimc {
    /// Display string such as `"Subtlety Rogue"`.
    pub fn full_spec_display(&self) -> String {
        if self.spec.is_empty() {
            self.class_display.clone()
        } else {
            format!("{} {}", title_case_spec(&self.spec), self.class_display)
        }
    }

    /// Canonical safe character directory key, e.g. `"subtlety_nemreaper"`.
    pub fn char_slug(&self) -> Result<String, String> {
        let base = if self.spec.is_empty() {
            self.character_name.clone()
        } else {
            format!("{}_{}", self.spec, self.character_name)
        };
        safe_slug(&base)
    }

    pub fn class_slug(&self) -> Result<String, String> {
        safe_slug(&self.class_token)
    }

    /// Regenerates a clean single-actor `.simc` profile exclusively from validated typed structs.
    pub fn render_simc(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("{}=\"{}\"\n", self.class_token, self.character_name));
        if let Some(lvl) = self.level {
            out.push_str(&format!("level={lvl}\n"));
        }
        if let Some(ref v) = self.race {
            out.push_str(&format!("race={v}\n"));
        }
        if let Some(ref v) = self.region {
            out.push_str(&format!("region={v}\n"));
        }
        if let Some(ref v) = self.server {
            out.push_str(&format!("server={v}\n"));
        }
        if let Some(ref v) = self.role {
            out.push_str(&format!("role={v}\n"));
        }
        if let Some(ref v) = self.professions {
            out.push_str(&format!("professions={v}\n"));
        }
        if let Some(v) = self.renown {
            out.push_str(&format!("renown={v}\n"));
        }
        if let Some(ref v) = self.position {
            out.push_str(&format!("position={v}\n"));
        }
        if !self.spec.is_empty() {
            out.push_str(&format!("spec={}\n", self.spec));
        }
        if let Some(ref v) = self.talents {
            out.push_str(&format!("talents={v}\n"));
        }
        if let Some(ref v) = self.omnium_talents {
            out.push_str(&format!("omnium_talents={v}\n"));
        }
        for item in &self.equipped_items {
            out.push_str(&item.to_simc_line());
            out.push('\n');
        }
        out
    }
}

fn title_case_spec(spec: &str) -> String {
    spec.split(['_', ' ', '-'])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut ch = w.chars();
            ch.next()
                .map(|c| c.to_uppercase().collect::<String>() + &ch.as_str().to_lowercase())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Strict filesystem-safe slug (`[a-z0-9_-]`), rejecting traversal, slashes, empty names,
/// and Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1..9`, `LPT1..9`).
/// Pure ASCII inputs keep the exact historical slug; inputs with dropped non-ASCII characters
/// receive a short deterministic hash suffix so non-Latin and accented names never fail or collide.
pub fn safe_slug(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains(':')
        || trimmed.contains('\0')
    {
        return Err(format!("unsafe identifier: '{raw}'"));
    }
    let mut out = String::with_capacity(trimmed.len());
    let mut prev_sep = false;
    let mut dropped_non_ascii = false;
    for ch in trimmed.chars() {
        if !ch.is_ascii() {
            if !ch.is_control() {
                dropped_non_ascii = true;
            }
            continue;
        }
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            out.push(c);
            prev_sep = false;
        } else if matches!(c, '_' | '-' | ' ') && !out.is_empty() && !prev_sep {
            out.push('_');
            prev_sep = true;
        }
    }
    while out.ends_with('_') || out.ends_with('-') {
        out.pop();
    }
    if dropped_non_ascii {
        let h = fnv1a_64(trimmed.as_bytes());
        let tag = format!("{:08x}", (h ^ (h >> 32)) as u32);
        if out.is_empty() {
            out = format!("u_{tag}");
        } else {
            if out.len() > 55 {
                out.truncate(55);
                while out.ends_with('_') || out.ends_with('-') {
                    out.pop();
                }
            }
            if out.is_empty() {
                out = format!("u_{tag}");
            } else {
                out.push('_');
                out.push_str(&tag);
            }
        }
    }
    if out.is_empty() {
        return Err(format!("empty safe slug for '{raw}'"));
    }
    if out.len() > 64 {
        out.truncate(64);
    }
    if is_windows_reserved_name(&out) {
        return Err(format!("reserved device name rejected: '{raw}'"));
    }
    Ok(out)
}

fn is_windows_reserved_name(s: &str) -> bool {
    let u = s.to_ascii_uppercase();
    matches!(
        u.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn sanitize_character_name(raw: &str) -> Option<String> {
    let stripped = raw.trim().trim_matches('"').trim();
    if stripped.is_empty() || stripped.contains("$(") || stripped.contains("${") {
        return None;
    }
    let cleaned: String = stripped
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '\''))
        .take(48)
        .collect();
    let trimmed = cleaned.trim().to_string();
    if trimmed.is_empty() || safe_slug(&trimmed).is_err() {
        return None;
    }
    Some(trimmed)
}

fn validate_simple_token(raw: &str, max_len: usize, allow_upper: bool) -> Option<String> {
    let v = raw.trim().trim_matches('"').trim();
    if v.is_empty()
        || v.len() > max_len
        || v.chars().any(char::is_whitespace)
        || has_forbidden_simc_chars(v)
        || v.contains("..")
        || v.contains('/')
    {
        return None;
    }
    let ok = v.bytes().all(|b| {
        b.is_ascii_lowercase()
            || b.is_ascii_digit()
            || matches!(b, b'_' | b'-')
            || (allow_upper && b.is_ascii_uppercase())
    });
    ok.then(|| v.to_string())
}

fn validate_professions(raw: &str) -> Option<String> {
    let v = raw.trim();
    if v.is_empty()
        || v.len() > 128
        || v.starts_with('/')
        || v.contains("..")
        || v.chars().any(char::is_whitespace)
        || has_forbidden_simc_chars(v)
    {
        return None;
    }
    let ok = v.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'_' | b'=' | b'/')
    });
    ok.then(|| v.to_ascii_lowercase())
}

fn validate_omnium_talents(raw: &str) -> Option<String> {
    let v = raw.trim();
    if v.is_empty()
        || v.len() > 256
        || v.chars().any(char::is_whitespace)
        || has_forbidden_simc_chars(v)
    {
        return None;
    }
    let ok = v
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b':' | b'/'));
    ok.then(|| v.to_string())
}

/// Parses and validates WoW `/simc` addon text into strict typed single-actor structs.
/// Strips any leading UTF-8 BOM, rejects template expansions (`$(...)`), ignores multi-actor
/// declarations, bare includes, and any non-allowlisted directives.
pub fn parse_simc_text(text: &str) -> Result<ParsedSimc, String> {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let mut found_class: Option<WowClass> = None;
    let mut char_name = String::new();
    let mut spec = String::new();
    let mut level: Option<u32> = None;
    let mut race: Option<String> = None;
    let mut region: Option<String> = None;
    let mut server: Option<String> = None;
    let mut role: Option<String> = None;
    let mut talents: Option<String> = None;
    let mut professions: Option<String> = None;
    let mut renown: Option<u32> = None;
    let mut position: Option<String> = None;
    let mut omnium_talents: Option<String> = None;
    let mut equipped_items: Vec<ValidatedItem> = Vec::new();
    let mut equipped_ilvls: Vec<u32> = Vec::new();
    let mut bag_items: Vec<BagItem> = Vec::new();
    let mut last_comment: Option<String> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim_start_matches('\u{FEFF}').trim();
        if line.is_empty() {
            continue;
        }
        if let Some(comment_body) = line.strip_prefix('#') {
            let trimmed = comment_body.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                last_comment = None;
                continue;
            }
            // Commented bag item line like `# head=,id=271510,...`
            if let Some(validated) = parse_validated_item_line(trimmed) {
                let (name, ilvl_from_comment) = last_comment
                    .as_deref()
                    .map(simc_input::split_name_ilvl)
                    .map(|(n, l)| ((!n.is_empty()).then_some(n), l))
                    .unwrap_or((None, None));
                let ilevel = validated.ilevel.or(ilvl_from_comment);
                let item_spec = validated.to_item_spec();
                bag_items.push(BagItem {
                    name,
                    ilevel,
                    item: validated,
                    spec: item_spec,
                });
                last_comment = None;
            } else {
                last_comment = Some(trimmed.to_string());
            }
            continue;
        }

        if line.contains("$(") || line.contains("${") || line.contains('\0') {
            last_comment = None;
            continue;
        }

        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim();
            let val = v.trim();
            if key.chars().any(char::is_whitespace) {
                last_comment = None;
                continue;
            }
            if let Some(wc) = lookup_class(key) {
                // Single-actor allowlist: only accept the first actor header; ignore any later actors.
                if found_class.is_none()
                    && !val.contains('\n')
                    && let Some(clean_name) = sanitize_character_name(val)
                {
                    // Reject trailing tokens outside closing quote (e.g. rogue="Name" input=evil.simc)
                    let unquoted_ok = if let Some(after_open) = val.strip_prefix('"') {
                        after_open
                            .find('"')
                            .is_some_and(|end| after_open[end + 1..].trim().is_empty())
                    } else {
                        !val.chars().any(char::is_whitespace)
                    };
                    if unquoted_ok {
                        found_class = Some(wc);
                        char_name = clean_name;
                    }
                }
                last_comment = None;
                continue;
            }
            match key.to_ascii_lowercase().as_str() {
                "spec" => {
                    if let Some(s) = validate_simple_token(&val.to_ascii_lowercase(), 32, false) {
                        spec = s;
                    }
                }
                "level" => {
                    if let Ok(n) = val.parse::<u32>()
                        && (1..=200).contains(&n)
                    {
                        level = Some(n);
                    }
                }
                "race" => {
                    if let Some(s) = validate_simple_token(&val.to_ascii_lowercase(), 32, false) {
                        race = Some(s);
                    }
                }
                "region" => {
                    let low = val.to_ascii_lowercase();
                    if (2..=8).contains(&low.len()) && low.bytes().all(|b| b.is_ascii_lowercase()) {
                        region = Some(low);
                    }
                }
                "server" => {
                    if let Some(s) = validate_simple_token(val, 48, true) {
                        server = Some(s);
                    }
                }
                "role" => {
                    let low = val.to_ascii_lowercase();
                    if matches!(
                        low.as_str(),
                        "attack" | "spell" | "tank" | "heal" | "dps" | "hybrid"
                    ) {
                        role = Some(low);
                    }
                }
                "talents" => {
                    if is_valid_talent_string(val) {
                        talents = Some(val.to_string());
                    }
                }
                "professions" => {
                    if let Some(p) = validate_professions(val) {
                        professions = Some(p);
                    }
                }
                "renown" => {
                    if let Ok(n) = val.parse::<u32>()
                        && n <= 200
                    {
                        renown = Some(n);
                    }
                }
                "position" => {
                    let low = val.to_ascii_lowercase();
                    if matches!(
                        low.as_str(),
                        "back" | "front" | "ranged_back" | "ranged_front"
                    ) {
                        position = Some(low);
                    }
                }
                "omnium_talents" => {
                    if let Some(o) = validate_omnium_talents(val) {
                        omnium_talents = Some(o);
                    }
                }
                _ => {
                    if let Some(validated) = parse_validated_item_line(line) {
                        let ilvl_from_comment = last_comment
                            .as_deref()
                            .and_then(|c| simc_input::split_name_ilvl(c).1);
                        if let Some(ilvl) = validated.ilevel.or(ilvl_from_comment)
                            && ilvl > 1
                        {
                            equipped_ilvls.push(ilvl);
                        }
                        if let Some(pos) = equipped_items
                            .iter()
                            .position(|existing| existing.slot == validated.slot)
                        {
                            equipped_items[pos] = validated;
                        } else {
                            equipped_items.push(validated);
                        }
                    }
                }
            }
        }
        last_comment = None;
    }

    let Some(wc) = found_class else {
        return Err(copy::ERR_INVALID_SIMC.into());
    };
    let equipped_count = equipped_items.len();
    if char_name.is_empty() || (equipped_count == 0 && spec.is_empty()) {
        return Err(copy::ERR_INVALID_SIMC.into());
    }

    let avg_ilvl = if equipped_ilvls.is_empty() {
        None
    } else {
        let sum: u64 = equipped_ilvls.iter().map(|&x| x as u64).sum();
        Some((sum as f64 / equipped_ilvls.len() as f64).round() as u32)
    };

    Ok(ParsedSimc {
        class_token: wc.token.to_string(),
        class_display: wc.display.to_string(),
        class_id: wc.class_id,
        armor_subclass: wc.armor_subclass,
        character_name: char_name,
        spec,
        level,
        race,
        region,
        server,
        role,
        talents,
        professions,
        renown,
        position,
        omnium_talents,
        avg_ilvl,
        equipped_count,
        equipped_items,
        bag_items,
    })
}

/// Regenerates a strictly allowlisted single-actor `.simc` profile from pasted text.
/// Arbitrary raw lines, includes, template expansions, file-writing directives, and extra actors
/// are never forwarded.
#[cfg_attr(not(test), allow(dead_code))]
pub fn sanitize_simc_profile(raw: &str) -> Result<String, String> {
    parse_simc_text(raw).map(|p| p.render_simc())
}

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
            DropTrack::Veteran => 308,
            DropTrack::Champion => 315,
            DropTrack::Hero => 328,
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

const EMBELLISHMENT_LIMIT_CATEGORY: u32 = 512;
const EMBELLISHMENT_LIMIT_MAX: u32 = 2;

/// SimulationCraft pre-flight spec support status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpecSimSupport {
    /// Fully supported DPS specialization.
    Supported,
    /// Runnable for DPS rankings with a non-blocking advisory note (Augmentation Evoker or Tanks).
    Advisory {
        headline: &'static str,
        detail: &'static str,
    },
    /// Blocked before launching SimC because SimC does not support healing simulations.
    UnsupportedHealer {
        spec_display: String,
        message: String,
    },
}

/// Checks whether SimulationCraft supports simulating `parsed`'s class/spec.
pub fn check_spec_sim_support(parsed: &ParsedSimc) -> SpecSimSupport {
    match (parsed.class_token.as_str(), parsed.spec.as_str()) {
        ("paladin", "holy")
        | ("priest", "discipline" | "holy")
        | ("shaman", "restoration")
        | ("monk", "mistweaver")
        | ("evoker", "preservation")
        | ("druid", "restoration") => {
            let spec_display = parsed.full_spec_display();
            let message = format!(
                "SimulationCraft does not support healer simulations for {spec_display} \
                 (most healer specs exit with code 40 and Restoration Druid outputs stub DPS with 0 HPS). \
                 Use Questionably Epic Live for healer gear comparisons."
            );
            SpecSimSupport::UnsupportedHealer {
                spec_display,
                message,
            }
        }
        ("evoker", "augmentation") => SpecSimSupport::Advisory {
            headline: "Augmentation Evoker: limited SimulationCraft support",
            detail: "SimC models personal damage only without ally buff contributions; treat rankings cautiously.",
        },
        ("deathknight", "blood")
        | ("demonhunter", "vengeance")
        | ("druid", "guardian")
        | ("monk", "brewmaster")
        | ("paladin", "protection")
        | ("warrior", "protection") => SpecSimSupport::Advisory {
            headline: "Tank spec: DPS-only ranking",
            detail: "Local sims rank upgrades by DPS only and do not model survivability or mitigation.",
        },
        _ => SpecSimSupport::Supported,
    }
}

/// Per-category equip limit from Raidbots `itemLimit` (e.g. category 512 embellishments max 2,
/// category 704 Plume trinkets max 1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ItemLimit {
    pub category: u32,
    pub quantity: u32,
}

/// Minimal item metadata needed for weapon-hand legality, unique-equipped deduplication,
/// and `itemLimit` enforcement in Top Gear and Droptimizer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ItemMeta {
    pub inventory_type: u32,
    pub item_subclass: u32,
    pub unique_equipped: bool,
    pub item_limit: Option<ItemLimit>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WeaponHandedness {
    OneHand,
    TwoHand,
    Unknown,
}

fn is_two_handed_weapon(inv: u32, sub: u32) -> bool {
    inv == 17 || inv == 15 || (inv == 26 && sub != 19)
}

fn spec_always_two_handed(class_token: &str, spec: &str) -> bool {
    matches!(
        (class_token, spec),
        ("deathknight", "blood" | "unholy")
            | ("druid", "feral" | "guardian")
            | ("hunter", "beast_mastery" | "marksmanship")
            | ("paladin", "retribution")
            | ("warrior", "arms")
    )
}

fn name_hints_two_handed(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    low.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| {
        matches!(
            w,
            "staff"
                | "stave"
                | "greatstaff"
                | "warstaff"
                | "battlestaff"
                | "quarterstaff"
                | "polearm"
                | "greatsword"
                | "greataxe"
                | "greatmace"
                | "halberd"
                | "longbow"
                | "crossbow"
                | "shortbow"
                | "warbow"
                | "gun"
                | "rifle"
                | "shotgun"
                | "blunderbuss"
                | "claymore"
        )
    })
}

/// Resolves weapon handedness from Raidbots item metadata first, falling back to spec guarantees
/// and unambiguous 2H name hints when Raidbots metadata is unavailable. Never guesses `OneHand`
/// without metadata so missing data fails closed rather than creating illegal 2H+OH pairings.
fn classify_bag_weapon(
    class_token: &str,
    spec: &str,
    item_id: u32,
    bag_name: Option<&str>,
    item_meta: &HashMap<u32, ItemMeta>,
) -> WeaponHandedness {
    if let Some(m) = item_meta.get(&item_id) {
        if is_two_handed_weapon(m.inventory_type, m.item_subclass) {
            return WeaponHandedness::TwoHand;
        }
        if matches!(m.inventory_type, 13 | 14 | 21 | 22 | 23)
            || (m.inventory_type == 26 && m.item_subclass == 19)
        {
            return WeaponHandedness::OneHand;
        }
        return WeaponHandedness::Unknown;
    }
    if spec_always_two_handed(class_token, spec) {
        return WeaponHandedness::TwoHand;
    }
    if bag_name.is_some_and(name_hints_two_handed) {
        return WeaponHandedness::TwoHand;
    }
    WeaponHandedness::Unknown
}

type RbFileStamp = (SystemTime, u64);

fn rb_file_stamp(path: &Path) -> Result<RbFileStamp, String> {
    let meta = fs::metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    Ok((meta.modified().unwrap_or(UNIX_EPOCH), meta.len()))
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

/// Scans ONLY `(id, inventoryType, itemSubClass, uniqueEquipped, itemLimit)` from
/// `rb_equippable-items.json` bytes using the selective byte scanner (skipping stats, sources,
/// bonus lists, and descriptions without serde DOM allocation).
fn scan_raidbots_item_meta_bytes(bytes: &[u8]) -> Result<HashMap<u32, ItemMeta>, String> {
    let mut map = HashMap::with_capacity((bytes.len() / 460).min(131_072));
    let mut sc = Scanner::new(bytes);
    sc.read_array(|_, s| {
        let mut id: Option<u32> = None;
        let mut inventory_type = 0u32;
        let mut item_subclass = 0u32;
        let mut unique_equipped = false;
        let mut item_limit: Option<ItemLimit> = None;
        s.read_object(|key, s| match key {
            b"id" => {
                id = Some(s.read_u32()?);
                Ok(())
            }
            b"inventoryType" => {
                inventory_type = scan_u32_or_null(s)?;
                Ok(())
            }
            b"itemSubClass" => {
                item_subclass = scan_u32_or_null(s)?;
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
            _ => s.skip_value(),
        })?;
        let id = id.ok_or("missing field `id`")?;
        map.insert(
            id,
            ItemMeta {
                inventory_type,
                item_subclass,
                unique_equipped,
                item_limit,
            },
        );
        Ok(())
    })?;
    sc.expect_eof()?;
    Ok(map)
}

#[allow(clippy::type_complexity)]
static ITEM_META_CACHE: OnceLock<Mutex<Option<(PathBuf, RbFileStamp, Arc<HashMap<u32, ItemMeta>>)>>> =
    OnceLock::new();

/// Cached loader for `(inventoryType, itemSubClass, uniqueEquipped, itemLimit)` metadata keyed
/// by `(path, mtime, len)` so repeated runs share one `Arc` without re-reading the 53 MB JSON.
pub fn load_raidbots_item_meta_cached(rb_dir: &Path) -> Result<Arc<HashMap<u32, ItemMeta>>, String> {
    let path = rb_dir.join("rb_equippable-items.json");
    let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
    let stamp = rb_file_stamp(&path)?;
    let lock = ITEM_META_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(g) = lock.lock()
        && let Some((ref p, st, ref cached)) = *g
        && *p == canonical
        && st == stamp
    {
        return Ok(Arc::clone(cached));
    }
    let bytes =
        fs::read(&path).map_err(|e| format!("read rb_equippable-items.json: {e}"))?;
    let map = scan_raidbots_item_meta_bytes(&bytes)
        .map_err(|e| format!("parse rb_equippable-items.json: {e}"))?;
    let arc = Arc::new(map);
    if let Ok(mut g) = lock.lock() {
        *g = Some((canonical, stamp, Arc::clone(&arc)));
    }
    Ok(arc)
}

fn paired_slot(slot: &str) -> Option<&'static str> {
    match slot {
        "finger1" => Some("finger2"),
        "finger2" => Some("finger1"),
        "trinket1" => Some("trinket2"),
        "trinket2" => Some("trinket1"),
        _ => None,
    }
}

/// Checks whether a candidate final equipment loadout (`slot -> (item_id, has_active_embellishment)`)
/// violates paired ring/trinket uniqueness, unique-equipped weapon deduplication across
/// `main_hand`/`off_hand` (failing closed when `uniqueEquipped` metadata is missing on a swap
/// that modifies a weapon hand), Raidbots `itemLimit` category caps, or the max-2 embellishment cap.
fn loadout_violates_constraints(
    slots: &HashMap<&str, (u32, bool)>,
    item_meta: &HashMap<u32, ItemMeta>,
    touched_weapon_slot: bool,
) -> bool {
    if slots
        .get("finger1")
        .zip(slots.get("finger2"))
        .is_some_and(|(a, b)| a.0 == b.0)
    {
        return true;
    }
    if slots
        .get("trinket1")
        .zip(slots.get("trinket2"))
        .is_some_and(|(a, b)| a.0 == b.0)
    {
        return true;
    }
    if let Some((mh, oh)) = slots.get("main_hand").zip(slots.get("off_hand"))
        && mh.0 == oh.0
        && match item_meta.get(&mh.0) {
            Some(m) => m.unique_equipped,
            None => touched_weapon_slot,
        }
    {
        return true;
    }

    let mut cat_counts: HashMap<u32, (u32, u32)> = HashMap::new();
    for &(id, has_emb) in slots.values() {
        let mut counted_emb = false;
        if let Some(lim) = item_meta.get(&id).and_then(|m| m.item_limit)
            && lim.category > 0
            && lim.quantity > 0
        {
            let entry = cat_counts.entry(lim.category).or_insert((0, lim.quantity));
            entry.0 += 1;
            entry.1 = entry.1.min(lim.quantity);
            if lim.category == EMBELLISHMENT_LIMIT_CATEGORY {
                counted_emb = true;
            }
        }
        if has_emb && !counted_emb {
            let entry = cat_counts
                .entry(EMBELLISHMENT_LIMIT_CATEGORY)
                .or_insert((0, EMBELLISHMENT_LIMIT_MAX));
            entry.0 += 1;
            entry.1 = entry.1.min(EMBELLISHMENT_LIMIT_MAX);
        }
    }
    cat_counts.values().any(|&(count, limit)| count > limit)
}

/// Slots that can receive manual Vault/Jeweler sockets in Midnight Season 2 even when
/// Raidbots static data reports `hasSockets: false`.
fn socketable_slot_cap(slot: &str) -> usize {
    match slot {
        "head" | "wrist" | "waist" => 1,
        "neck" => 2,
        _ => 0,
    }
}

/// Builds the `.simc` input (regenerated strictly from validated `ParsedSimc` structs +
/// profilesets/scale factors) and optional `meta.json` entries.
#[cfg_attr(not(test), allow(dead_code))]
pub fn generate_simc_input(
    parsed: &ParsedSimc,
    sim_type: SimType,
    raidbots_dir: Option<&Path>,
    drop_ilvl: Option<u32>,
) -> Result<GeneratedSimInput, String> {
    let empty_meta = HashMap::new();
    let loaded_meta = if sim_type == SimType::TopGear {
        raidbots_dir.and_then(|dir| load_raidbots_item_meta_cached(dir).ok())
    } else {
        None
    };
    let meta_ref = loaded_meta.as_deref().unwrap_or(&empty_meta);
    generate_simc_input_with_meta(parsed, sim_type, raidbots_dir, drop_ilvl, meta_ref)
}

fn generate_simc_input_with_meta(
    parsed: &ParsedSimc,
    sim_type: SimType,
    raidbots_dir: Option<&Path>,
    drop_ilvl: Option<u32>,
    top_gear_item_meta: &HashMap<u32, ItemMeta>,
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
                .and_then(|eq| top_gear_item_meta.get(&eq.id))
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
                        top_gear_item_meta,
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
                    if loadout_violates_constraints(
                        &final_loadout,
                        top_gear_item_meta,
                        touched_weapon,
                    ) {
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
            let Some(rb_dir) = raidbots_dir else {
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
            let scan = build_droptimizer_candidates(parsed, rb_dir)?;
            let dual_wield = spec_dual_wields(&parsed.class_token, &parsed.spec);
            let is_fury = parsed.class_token == "warrior" && parsed.spec == "fury";
            let is_outlaw = parsed.class_token == "rogue" && parsed.spec == "outlaw";
            let allow_off_hand = allow_droptimizer_off_hand(
                &parsed.class_token,
                &parsed.spec,
                equipped_by_slot.contains_key("main_hand"),
                equipped_by_slot.contains_key("off_hand"),
                scan.equipped_main_hand,
            );
            body.push_str(&format!(
                "# Nem Sim Coach — Droptimizer (ilvl {target_ilvl})\n"
            ));
            let mut seen_key: HashSet<(String, u32)> = HashSet::new();
            for cand in scan.candidates {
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
                    if loadout_violates_constraints(&final_loadout, &scan.item_meta, touched_weapon)
                    {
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
#[cfg_attr(not(test), allow(dead_code))]
pub fn build_top_gear_combo_pass(
    parsed: &ParsedSimc,
    pass1_meta: &[GeneratedMetaEntry],
    pass1_stages: &[(Tag, engine::simc_json::Stage)],
    max_slots: usize,
    max_combos: usize,
    raidbots_dir: Option<&Path>,
) -> Option<GeneratedSimInput> {
    let empty_meta = HashMap::new();
    let loaded_meta = raidbots_dir.and_then(|dir| load_raidbots_item_meta_cached(dir).ok());
    let meta_ref = loaded_meta.as_deref().unwrap_or(&empty_meta);
    build_top_gear_combo_pass_with_meta(
        parsed,
        pass1_meta,
        pass1_stages,
        max_slots,
        max_combos,
        meta_ref,
    )
}

pub fn build_top_gear_combo_pass_with_meta(
    parsed: &ParsedSimc,
    pass1_meta: &[GeneratedMetaEntry],
    pass1_stages: &[(Tag, engine::simc_json::Stage)],
    max_slots: usize,
    max_combos: usize,
    item_meta: &HashMap<u32, ItemMeta>,
) -> Option<GeneratedSimInput> {
    let max_slots = max_slots.min(6);
    if pass1_stages.is_empty() || max_slots < 2 || max_combos == 0 {
        return None;
    }

    // Parse bag index from `bag_<slot>_<idx>_...` to ensure one physical bag item (or item id)
    // isn't duplicated across finger1+finger2 or trinket1+trinket2 in the same combo.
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

    // Best single-slot swaps first; pick at most one winning item per distinct slot and never
    // reuse the same bag_idx or duplicate an item_id across paired ring/trinket slots.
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
                        // Fail closed: reject unverified main_hand whenever an off_hand is present
                        // or being swapped in.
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

    // Build combinations of sizes 2..=winners.len(), prioritizing the full combination of all
    // winners first, then pairs/triples, short-circuiting as soon as `max_combos` is reached.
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
        gen_subsets(0, n, k, max_combos, &mut cur, &mut combos, &combo_is_illegal);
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
            body.push_str(&format!("profileset.\"{ps_name}\"+={}={}\n", w.slot, w.simc_val));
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

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Pass2MergeResult {
    Merged,
    Cancelled,
    Failed(String),
}

/// Merges Pass 2 combo stage outputs into Pass 1 `staged_outputs` using sibling files so any
/// failure or cancellation leaves every Pass 1 stage file on disk completely unmodified.
pub(crate) fn merge_pass2_staged_outputs_cancellable<F>(
    staging_dir: &Path,
    run_id: &str,
    staged_outputs: &mut BTreeMap<Tag, PathBuf>,
    combo_outputs: &BTreeMap<Tag, PathBuf>,
    is_cancelled_fn: F,
) -> Pass2MergeResult
where
    F: Fn() -> bool,
{
    if is_cancelled_fn() {
        return Pass2MergeResult::Cancelled;
    }
    if combo_outputs.len() != staged_outputs.len() {
        return Pass2MergeResult::Failed(format!(
            "Pass 2 produced {} of {} expected stage outputs",
            combo_outputs.len(),
            staged_outputs.len()
        ));
    }
    let mut merged_paths: BTreeMap<Tag, PathBuf> = BTreeMap::new();
    for (&tag, combo_path) in combo_outputs {
        if is_cancelled_fn() {
            return Pass2MergeResult::Cancelled;
        }
        let merged_dst = staging_dir.join(format!("{run_id}_merged_{}.json", tag.code()));
        let Some(base_path) = staged_outputs.get(&tag) else {
            return Pass2MergeResult::Failed(format!("missing Pass 1 stage {}", tag.long()));
        };
        let b_txt = match fs::read_to_string(base_path) {
            Ok(t) => t,
            Err(e) => {
                return Pass2MergeResult::Failed(format!(
                    "read Pass 1 stage {}: {e}",
                    tag.long()
                ));
            }
        };
        let e_txt = match fs::read_to_string(combo_path) {
            Ok(t) => t,
            Err(e) => {
                return Pass2MergeResult::Failed(format!(
                    "read Pass 2 stage {}: {e}",
                    tag.long()
                ));
            }
        };
        let merged = match merge_stage_json_profilesets(&b_txt, &e_txt) {
            Ok(m) => m,
            Err(e) => {
                return Pass2MergeResult::Failed(format!(
                    "merge Pass 2 stage {}: {e}",
                    tag.long()
                ));
            }
        };
        if is_cancelled_fn() {
            return Pass2MergeResult::Cancelled;
        }
        if let Err(e) = write_atomic_bytes(&merged_dst, merged.as_bytes()) {
            return Pass2MergeResult::Failed(format!(
                "write merged stage {}: {e}",
                tag.long()
            ));
        }
        merged_paths.insert(tag, merged_dst);
    }
    if is_cancelled_fn() {
        return Pass2MergeResult::Cancelled;
    }
    *staged_outputs = merged_paths;
    Pass2MergeResult::Merged
}

/// Merges Pass 2 combo stage outputs into Pass 1 `staged_outputs` using sibling files so any
/// failure on a later stage leaves every Pass 1 stage file on disk completely unmodified.
/// Returns `true` and swaps `staged_outputs` only if every stage merges cleanly.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn merge_pass2_staged_outputs(
    staging_dir: &Path,
    run_id: &str,
    staged_outputs: &mut BTreeMap<Tag, PathBuf>,
    combo_outputs: &BTreeMap<Tag, PathBuf>,
) -> bool {
    matches!(
        merge_pass2_staged_outputs_cancellable(
            staging_dir,
            run_id,
            staged_outputs,
            combo_outputs,
            || false
        ),
        Pass2MergeResult::Merged
    )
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

#[derive(Clone, Debug)]
struct DropCandidate {
    id: u32,
    name: String,
    slot: String,
    inventory_type: u32,
    item_subclass: u32,
    socket_count: usize,
    max_fixed_ilvl: Option<u32>,
    source: String,
    boss: String,
}

fn spec_primary_stats(class_token: &str, spec: &str) -> &'static [u32] {
    // WoW Stat IDs: 3=Agi, 4=Str, 5=Int, 71=Str/Agi/Int, 72=Str/Agi, 73=Agi/Int, 74=Str/Int
    match (class_token, spec) {
        ("deathknight", _) | ("warrior", _) => &[4, 71, 72, 74],
        ("paladin", "holy") => &[5, 71, 73, 74],
        ("paladin", _) => &[4, 71, 72, 74],
        ("demonhunter", "devourer") => &[5, 71, 73, 74],
        ("hunter", _) | ("rogue", _) | ("demonhunter", _) => &[3, 71, 72, 73],
        ("monk", "mistweaver") => &[5, 71, 73, 74],
        ("monk", _) => &[3, 71, 72, 73],
        ("druid", "balance" | "restoration") => &[5, 71, 73, 74],
        ("druid", _) => &[3, 71, 72, 73],
        ("shaman", "enhancement") => &[3, 71, 72, 73],
        ("shaman", _) => &[5, 71, 73, 74],
        _ => &[5, 71, 73, 74], // mage, priest, warlock, evoker
    }
}

fn spec_dual_wields(class_token: &str, spec: &str) -> bool {
    matches!(
        (class_token, spec),
        ("rogue", _)
            | ("demonhunter", _)
            | ("deathknight", "frost")
            | ("hunter", "survival")
            | ("monk", "windwalker" | "brewmaster")
            | ("shaman", "enhancement")
            | ("warrior", "fury")
    )
}

fn spec_uses_shield(class_token: &str, spec: &str) -> bool {
    matches!(
        (class_token, spec),
        ("warrior", "protection")
            | ("paladin", "protection" | "holy")
            | ("shaman", "elemental" | "restoration")
    )
}

fn spec_uses_caster_offhand(class_token: &str, spec: &str) -> bool {
    matches!(
        (class_token, spec),
        ("mage", _)
            | ("priest", _)
            | ("warlock", _)
            | ("evoker", _)
            | ("druid", "balance" | "restoration")
            | ("monk", "mistweaver")
            | ("paladin", "holy")
            | ("shaman", "elemental" | "restoration")
    )
}

fn spec_weapon_subclasses(class_token: &str, spec: &str) -> &'static [u32] {
    // WoW weapon itemSubClass IDs:
    // 0=1H Axe, 1=2H Axe, 2=Bow, 3=Gun, 4=1H Mace, 5=2H Mace, 6=Polearm,
    // 7=1H Sword, 8=2H Sword, 9=Warglaive, 10=Staff, 13=Fist, 15=Dagger, 18=Crossbow, 19=Wand
    match (class_token, spec) {
        ("hunter", "survival") => &[0, 1, 6, 7, 8, 10, 15],
        ("hunter", _) => &[2, 3, 18],
        ("rogue", "outlaw") => &[0, 4, 7, 13, 15],
        ("rogue", _) => &[15],
        ("demonhunter", "devourer") => &[9, 0, 7, 13, 15],
        ("demonhunter", _) => &[9, 0, 7, 13],
        ("deathknight", "frost") => &[0, 4, 7, 1, 5, 8],
        ("deathknight", _) => &[1, 5, 6, 8],
        ("warrior", "protection") => &[0, 4, 7],
        ("warrior", _) => &[1, 5, 6, 8],
        ("paladin", "retribution") => &[1, 5, 6, 8],
        ("paladin", _) => &[0, 4, 7],
        ("monk", "windwalker") => &[0, 4, 7, 13, 6, 10],
        ("monk", "brewmaster") => &[6, 10, 0, 4, 7, 13],
        ("monk", _) => &[4, 7, 10, 13],
        ("druid", "feral" | "guardian") => &[6, 10],
        ("druid", _) => &[4, 10, 15],
        ("shaman", "enhancement") => &[0, 4, 13],
        ("shaman", _) => &[0, 4, 10, 13, 15],
        ("evoker", _) => &[0, 4, 7, 10, 13, 15],
        ("mage" | "warlock", _) => &[7, 10, 15, 19],
        ("priest", _) => &[4, 10, 15, 19],
        _ => &[0, 1, 4, 5, 6, 7, 8, 10, 13, 15],
    }
}

fn inv_type_to_slot(inv: u32) -> Option<&'static str> {
    match inv {
        1 => Some("head"),
        2 => Some("neck"),
        3 => Some("shoulder"),
        5 | 20 => Some("chest"),
        6 => Some("waist"),
        7 => Some("legs"),
        8 => Some("feet"),
        9 => Some("wrist"),
        10 => Some("hands"),
        11 => Some("finger"),
        12 => Some("trinket"),
        13 | 17 | 21 => Some("weapon"),
        14 | 22 | 23 => Some("off_hand"),
        15 | 26 => Some("ranged"),
        16 => Some("back"),
        _ => None,
    }
}

struct DroptimizerScan {
    candidates: Vec<DropCandidate>,
    /// `(inventory_type, item_subclass)` for the character's equipped `main_hand`, if present in
    /// Raidbots equippable-items data.
    equipped_main_hand: Option<(u32, u32)>,
    /// Metadata for all items in `rb_equippable-items.json` (used for unique-equipped and
    /// `itemLimit` constraint checks against currently equipped items).
    item_meta: Arc<HashMap<u32, ItemMeta>>,
}

fn parse_season_number(name: &str) -> Option<u32> {
    let low = name.to_ascii_lowercase();
    let after = low.split("season").nth(1)?.trim_start();
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u32>().ok()
}

/// Returns `true` when Droptimizer may safely generate `off_hand` candidates against the
/// character's currently equipped weapons.
///
/// - Fury Warriors (Titan's Grip) can always dual-wield into `off_hand`.
/// - For all other specs:
///   - A confirmed 2H (`inventoryType == 17`) or 2H ranged (`15`, or `26` non-Wand) `main_hand`
///     always blocks `off_hand` candidates so SimC never crashes (exit 40/80) or sims 2H+OH.
///   - A confirmed 1H (`13`, `21`, or Wand `26`/`19`) `main_hand` allows `off_hand` candidates.
///   - Otherwise, an already-equipped `off_hand` allows `off_hand` candidates.
///   - If `off_hand` is absent and `main_hand` is an unknown/crafted ID not in Raidbots data,
///     `off_hand` candidates are skipped conservatively so crafted 2H weapons never break sims.
fn allow_droptimizer_off_hand(
    class_token: &str,
    spec: &str,
    has_equipped_main_hand: bool,
    has_equipped_off_hand: bool,
    equipped_mh_meta: Option<(u32, u32)>,
) -> bool {
    if class_token == "warrior" && spec == "fury" {
        return true;
    }
    if let Some((inv, sub)) = equipped_mh_meta {
        if inv == 17 || inv == 15 || (inv == 26 && sub != 19) {
            return false;
        }
        if matches!(inv, 13 | 21) || (inv == 26 && sub == 19) {
            return true;
        }
    }
    if has_equipped_off_hand {
        return true;
    }
    !has_equipped_main_hand
}

#[derive(Clone, Debug)]
struct ScannedDropItem {
    id: u32,
    name: String,
    item_class: u32,
    item_subclass: u32,
    inventory_type: u32,
    socket_count: usize,
    cosmetic: bool,
    non_seasonal: bool,
    max_fixed_ilvl: Option<u32>,
    stat_ids: Vec<u32>,
    sources: Vec<(i64, i64)>,
    specs: Vec<u32>,
    allowable_classes: Vec<u32>,
}

struct ScannedEquippableItems {
    items: Vec<ScannedDropItem>,
    item_meta: Arc<HashMap<u32, ItemMeta>>,
}

#[allow(clippy::type_complexity)]
static DROPTIMIZER_ITEMS_CACHE: OnceLock<
    Mutex<Option<(PathBuf, RbFileStamp, Arc<ScannedEquippableItems>)>>,
> = OnceLock::new();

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

fn scan_droptimizer_items_bytes(bytes: &[u8]) -> Result<ScannedEquippableItems, String> {
    #[derive(Deserialize)]
    struct Src {
        #[serde(rename = "instanceId", default)]
        instance: i64,
        #[serde(rename = "encounterId", default)]
        encounter: i64,
    }
    let cap = (bytes.len() / 460).min(131_072);
    let mut items = Vec::with_capacity(cap);
    let mut item_meta = HashMap::with_capacity(cap);
    let mut sc = Scanner::new(bytes);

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
                            max_fixed_ilvl = Some(max_fixed_ilvl.map_or(ilvl, |cur| cur.max(ilvl)));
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
        let socket_count = if socket_info_count > 0 {
            socket_info_count
        } else {
            usize::from(has_sockets)
        };
        items.push(ScannedDropItem {
            id,
            name,
            item_class,
            item_subclass,
            inventory_type,
            socket_count,
            cosmetic,
            non_seasonal,
            max_fixed_ilvl,
            stat_ids,
            sources,
            specs,
            allowable_classes,
        });
        Ok(())
    })?;
    sc.expect_eof()?;

    Ok(ScannedEquippableItems {
        items,
        item_meta: Arc::new(item_meta),
    })
}

fn load_droptimizer_items_cached(rb_dir: &Path) -> Result<Arc<ScannedEquippableItems>, String> {
    let path = rb_dir.join("rb_equippable-items.json");
    let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
    let stamp = rb_file_stamp(&path)?;
    let lock = DROPTIMIZER_ITEMS_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(g) = lock.lock()
        && let Some((ref p, st, ref cached)) = *g
        && *p == canonical
        && st == stamp
    {
        return Ok(Arc::clone(cached));
    }
    let bytes =
        fs::read(&path).map_err(|e| format!("read rb_equippable-items.json: {e}"))?;
    let scanned = scan_droptimizer_items_bytes(&bytes)
        .map_err(|e| format!("parse rb_equippable-items.json: {e}"))?;
    let arc = Arc::new(scanned);
    // Warm ITEM_META_CACHE with the exact same Arc so Top Gear reuses it for free.
    if let Ok(mut mg) = ITEM_META_CACHE.get_or_init(|| Mutex::new(None)).lock() {
        *mg = Some((canonical.clone(), stamp, Arc::clone(&arc.item_meta)));
    }
    if let Ok(mut g) = lock.lock() {
        *g = Some((canonical, stamp, Arc::clone(&arc)));
    }
    Ok(arc)
}

/// Builds current-season M+ / Raid / Delve Droptimizer candidates for any class/spec from Raidbots JSONs.
fn build_droptimizer_candidates(
    parsed: &ParsedSimc,
    rb_dir: &Path,
) -> Result<DroptimizerScan, String> {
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

    let inst_bytes = fs::read(rb_dir.join("rb_instances.json"))
        .map_err(|e| format!("read rb_instances.json: {e}"))?;
    let insts: Vec<Inst> =
        serde_json::from_slice(&inst_bytes).map_err(|e| format!("parse rb_instances.json: {e}"))?;
    let mut inst_meta: HashMap<i64, (String, String)> = HashMap::new();
    let mut enc_name: HashMap<(i64, i64), String> = HashMap::new();
    let mut active_raid_ids: HashSet<i64> = HashSet::new();
    let mut delve_ids: HashSet<i64> = HashSet::new();

    // Determine latest seasonal raid grouping (e.g. `-102` "Season 2 Raids") and delve season
    // (e.g. `-98` "Delves Season 2") when present so prior-season raids/delves and World Bosses
    // are not mixed into current-season Droptimizer pools.
    let latest_raid_season = insts
        .iter()
        .filter(|i| i.id < 0 && i.kind.contains("raid"))
        .filter_map(|i| parse_season_number(&i.name))
        .max();
    let latest_raid_encounters: HashSet<i64> = if let Some(max_s) = latest_raid_season {
        insts
            .iter()
            .filter(|i| {
                i.id < 0
                    && i.kind.contains("raid")
                    && parse_season_number(&i.name) == Some(max_s)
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
        inst_meta.insert(i.id, (i.name.clone(), i.kind.clone()));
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
                delve_ids.insert(i.id);
            }
        }
        for e in &i.encounters {
            enc_name.insert((i.id, e.id), e.name.clone());
        }
    }

    let scanned = load_droptimizer_items_cached(rb_dir)?;
    let primary_ok = spec_primary_stats(&parsed.class_token, &parsed.spec);
    let weapons_ok = spec_weapon_subclasses(&parsed.class_token, &parsed.spec);
    let any_primary: [u32; 7] = [3, 4, 5, 71, 72, 73, 74];
    let spec_id = engine::ksl::spec_id(&parsed.full_spec_display());
    let equipped_mh_id = parsed
        .equipped_items
        .iter()
        .find(|it| it.slot == "main_hand")
        .map(|it| it.id);
    let equipped_main_hand = equipped_mh_id
        .and_then(|id| scanned.item_meta.get(&id))
        .map(|m| (m.inventory_type, m.item_subclass));

    let mut out = Vec::new();
    for it in &scanned.items {
        if it.cosmetic || it.non_seasonal {
            continue;
        }
        let Some(slot) = inv_type_to_slot(it.inventory_type) else {
            continue;
        };
        if !it.allowable_classes.is_empty() && !it.allowable_classes.contains(&parsed.class_id) {
            continue;
        }
        let has_my_primary = it.stat_ids.iter().any(|s| primary_ok.contains(s));
        let has_any_primary = it.stat_ids.iter().any(|s| any_primary.contains(s));
        let usable = if it.inventory_type == 14 {
            spec_uses_shield(&parsed.class_token, &parsed.spec)
                && (has_my_primary || !has_any_primary)
        } else if it.inventory_type == 23 {
            spec_uses_caster_offhand(&parsed.class_token, &parsed.spec)
                && (has_my_primary || !has_any_primary)
        } else if it.inventory_type == 22 {
            it.item_class == 2
                && spec_dual_wields(&parsed.class_token, &parsed.spec)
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
        if !usable {
            continue;
        }

        // Find current-season M+ (-1), active raid, or delve source.
        let mut chosen_src: Option<(String, String)> = None;
        for &(inst_id, enc_id) in &it.sources {
            if inst_id == -1 {
                let d_name = enc_name
                    .get(&(-1, enc_id))
                    .cloned()
                    .unwrap_or_else(|| "Dungeon".into());
                let b_name = it
                    .sources
                    .iter()
                    .find(|x| x.0 == enc_id)
                    .and_then(|x| enc_name.get(&(x.0, x.1)).cloned());
                let boss = match b_name {
                    Some(b) => format!("{d_name} / {b}"),
                    None => d_name,
                };
                chosen_src = Some(("M+".into(), boss));
                break;
            }
            if active_raid_ids.contains(&inst_id) {
                let (r_name, _) = &inst_meta[&inst_id];
                let b_name = enc_name
                    .get(&(inst_id, enc_id))
                    .cloned()
                    .unwrap_or_default();
                chosen_src = Some((r_name.clone(), b_name));
                break;
            }
            if delve_ids.contains(&inst_id) {
                let (d_name, _) = &inst_meta[&inst_id];
                chosen_src = Some((d_name.clone(), String::new()));
                break;
            }
        }
        if let Some((source, boss)) = chosen_src {
            out.push(DropCandidate {
                id: it.id,
                name: it.name.clone(),
                slot: slot.to_string(),
                inventory_type: it.inventory_type,
                item_subclass: it.item_subclass,
                socket_count: it.socket_count,
                max_fixed_ilvl: it.max_fixed_ilvl,
                source,
                boss,
            });
        }
    }
    Ok(DroptimizerScan {
        candidates: out,
        equipped_main_hand,
        item_meta: Arc::clone(&scanned.item_meta),
    })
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
    // Apply mode-specific options cleanly for every stage (including DungeonRoute).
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimWarning {
    pub summary: String,
    pub log_tail: Vec<String>,
}

#[derive(Clone, Debug)]
pub enum SimMsg {
    Progress {
        stage_idx: usize,
        stage_total: usize,
        stage_label: String,
        elapsed_secs: u64,
        log_tail: Vec<String>,
    },
    Completed {
        char_key: String,
        run_id: String,
        player: String,
        warning: Option<SimWarning>,
    },
    Cancelled,
    Failed {
        message: String,
        details: String,
    },
}

pub struct SimRequest {
    pub simc_bin: PathBuf,
    pub root: PathBuf,
    pub parsed: ParsedSimc,
    pub sim_type: SimType,
    pub drop_ilvl: Option<u32>,
    pub stages: Vec<Tag>,
}

#[cfg(windows)]
pub(crate) mod win_job {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_INVALID_PARAMETER: i32 = 87;

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    pub(crate) struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    unsafe extern "system" {
        fn CreateJobObjectW(lp_job_attributes: *mut c_void, lp_name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            h_job: *mut c_void,
            job_object_information_class: u32,
            lp_job_object_information: *const c_void,
            cb_job_object_information_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(h_job: *mut c_void, h_process: *mut c_void) -> i32;
        fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32)
            -> *mut c_void;
        fn GetExitCodeProcess(h_process: *mut c_void, lp_exit_code: *mut u32) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    pub(crate) struct WinJobObject {
        handle: *mut c_void,
    }

    // SAFETY: A Windows Job Object HANDLE is safe to send between threads; ownership is unique
    // and CloseHandle is called once in Drop.
    unsafe impl Send for WinJobObject {}

    impl WinJobObject {
        pub(crate) fn new_kill_on_close() -> Option<Self> {
            // SAFETY: Passing null security attributes and null name creates an anonymous Job Object.
            let handle = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
            if handle.is_null() {
                return None;
            }
            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: `info` is repr(C), properly sized, and valid for the call duration.
            let ok = unsafe {
                SetInformationJobObject(
                    handle,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    (&info as *const JobObjectExtendedLimitInformation).cast::<c_void>(),
                    std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
                )
            };
            if ok == 0 {
                // SAFETY: `handle` was just created and is non-null.
                unsafe {
                    CloseHandle(handle);
                }
                return None;
            }
            Some(Self { handle })
        }

        pub(crate) fn assign_child(&self, child: &Child) -> bool {
            let proc_handle = child.as_raw_handle();
            // SAFETY: Both handles are valid OS handles owned by `self` and `child`.
            unsafe { AssignProcessToJobObject(self.handle, proc_handle) != 0 }
        }
    }

    impl Drop for WinJobObject {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                // SAFETY: `self.handle` is uniquely owned and closed once on Drop.
                unsafe {
                    CloseHandle(self.handle);
                }
                self.handle = std::ptr::null_mut();
            }
        }
    }

    pub(crate) fn is_process_alive(pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        // SAFETY: Standard Win32 query handle lookup by PID.
        let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if h.is_null() {
            return match std::io::Error::last_os_error().raw_os_error() {
                Some(ERROR_INVALID_PARAMETER) => false,
                Some(ERROR_ACCESS_DENIED) => true,
                _ => true,
            };
        }
        let mut code: u32 = 0;
        // SAFETY: `h` is a valid process handle and `code` is writable.
        let ok = unsafe { GetExitCodeProcess(h, &mut code) };
        // SAFETY: `h` is non-null and owned here.
        unsafe {
            CloseHandle(h);
        }
        if ok == 0 {
            true
        } else {
            code == STILL_ACTIVE
        }
    }
}

#[cfg(unix)]
pub(crate) fn is_process_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    // SAFETY: signal 0 performs only an existence/permission check without signaling the process.
    let rc = unsafe { kill(pid as i32, 0) };
    if rc == 0 {
        return true;
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(3) => false, // ESRCH on macOS/Linux
        Some(1) => true,  // EPERM
        _ => true,
    }
}

#[cfg(windows)]
pub(crate) fn is_process_alive(pid: u32) -> bool {
    win_job::is_process_alive(pid)
}

/// Removes orphaned `.run-stage-<pid>-*` staging folders under `<root>/<class>/<char>/sims/`
/// whose owning `<pid>` is no longer running. Active processes and the current PID are untouched.
pub fn sweep_stale_staging_dirs(root: &Path) -> usize {
    let mut swept = 0usize;
    let cur_pid = std::process::id();
    let Ok(classes) = fs::read_dir(root) else {
        return 0;
    };
    for class_entry in classes.flatten() {
        let Ok(chars) = fs::read_dir(class_entry.path()) else {
            continue;
        };
        for char_entry in chars.flatten() {
            let sims_dir = char_entry.path().join("sims");
            let Ok(entries) = fs::read_dir(&sims_dir) else {
                continue;
            };
            for e in entries.flatten() {
                let path = e.path();
                if !path.is_dir() {
                    continue;
                }
                let name = e.file_name();
                let Some(name_str) = name.to_str() else {
                    continue;
                };
                let Some(rest) = name_str.strip_prefix(".run-stage-") else {
                    continue;
                };
                let Some(pid_str) = rest.split('-').next() else {
                    continue;
                };
                let Ok(pid) = pid_str.parse::<u32>() else {
                    continue;
                };
                if pid == cur_pid || is_process_alive(pid) {
                    continue;
                }
                if fs::remove_dir_all(&path).is_ok() {
                    swept += 1;
                }
            }
        }
    }
    swept
}

/// Synchronized cancellation, commit-phase, and child process ownership state.
/// Holding this single mutex across the final cancellation check, `Command::spawn()`, and
/// child registration makes app-close orphan-child races and publish-cancel races impossible.
#[derive(Default)]
pub(crate) struct RunnerChildState {
    pub(crate) cancelled: bool,
    pub(crate) committing: bool,
    pub(crate) child: Option<Child>,
    #[cfg(windows)]
    pub(crate) job: Option<win_job::WinJobObject>,
}

pub(crate) type ChildPipes = (Option<ChildStdout>, Option<ChildStderr>);

/// Checks cancellation, spawns `cmd`, assigns it to a Windows Job Object with
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, and registers the `Child` all under the same lock.
/// Returns `Ok(None)` if already cancelled before spawn.
pub(crate) fn spawn_guarded(
    state: &Mutex<RunnerChildState>,
    cmd: &mut Command,
) -> Result<Option<ChildPipes>, String> {
    let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
    if g.cancelled {
        return Ok(None);
    }
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    #[cfg(windows)]
    {
        if let Some(job) = win_job::WinJobObject::new_kill_on_close()
            && job.assign_child(&child)
        {
            g.job = Some(job);
        }
    }
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    g.child = Some(child);
    Ok(Some((stdout, stderr)))
}

/// Marks the runner cancelled and synchronously kills + reaps any active child process.
pub(crate) fn cancel_and_reap(state: &Mutex<RunnerChildState>) {
    let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
    g.cancelled = true;
    #[cfg(windows)]
    let _job = g.job.take();
    if let Some(mut c) = g.child.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
}

fn is_cancelled(state: &Mutex<RunnerChildState>) -> bool {
    state.lock().unwrap_or_else(|e| e.into_inner()).cancelled
}

pub(crate) struct CommitGuard<'a> {
    state: &'a Mutex<RunnerChildState>,
}

impl Drop for CommitGuard<'_> {
    fn drop(&mut self) {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.committing = false;
    }
}

/// Atomically enters the commit/publish phase if not cancelled.
/// Once entered, `App::drop` will join the worker so publish completes cleanly or rolls back.
pub(crate) fn try_begin_commit(state: &Mutex<RunnerChildState>) -> Option<CommitGuard<'_>> {
    let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
    if g.cancelled {
        return None;
    }
    g.committing = true;
    Some(CommitGuard { state })
}

struct StagingDirGuard {
    path: PathBuf,
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Handle for an active background SimulationCraft run.
/// Dropping this handle kills + reaps any active `simc` child process, while leaving staging
/// cleanup strictly to the worker thread so cancel never races with publish.
pub struct SimJobHandle {
    pub rx: Receiver<SimMsg>,
    state: Arc<Mutex<RunnerChildState>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl SimJobHandle {
    pub fn cancel(&self) {
        cancel_and_reap(&self.state);
    }

    pub fn is_committing(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .committing
    }

    /// Joins the worker thread if it is currently in the short publish/commit phase (used on
    /// app shutdown so atomic publish finishes or rolls back cleanly before process exit).
    pub fn join_if_committing(&mut self) {
        if self.is_committing()
            && let Some(h) = self.worker.take()
        {
            let _ = h.join();
        }
    }

    #[cfg(test)]
    pub(crate) fn from_rx_for_test(rx: Receiver<SimMsg>) -> Self {
        Self {
            rx,
            state: Arc::new(Mutex::new(RunnerChildState::default())),
            worker: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn from_parts_for_test(
        rx: Receiver<SimMsg>,
        state: Arc<Mutex<RunnerChildState>>,
        worker: Option<std::thread::JoinHandle<()>>,
    ) -> Self {
        Self { rx, state, worker }
    }
}

impl Drop for SimJobHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub fn start_local_sim(req: SimRequest, ctx: eframe::egui::Context) -> SimJobHandle {
    let (tx, rx) = channel();
    let state = Arc::new(Mutex::new(RunnerChildState::default()));

    let c_state = state.clone();

    let worker = std::thread::spawn(move || {
        run_local_sim(req, &c_state, &tx, &ctx);
        ctx.request_repaint();
    });

    SimJobHandle {
        rx,
        state,
        worker: Some(worker),
    }
}

static RUN_ID_SEQ: AtomicU64 = AtomicU64::new(0);

/// Generates a collision-safe, lowercase ASCII run ID unique across rapid runs and multiple
/// app instances on case-insensitive Windows/macOS filesystems.
pub fn generate_run_id(sim_type: SimType) -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = RUN_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    format!("local_{}_{millis}_{pid:x}_{seq:x}", sim_type.slug())
}

/// Reads output chunks incrementally, splitting on `\r` OR `\n` (collapsing `\r\n`) so SimC
/// progress updates stream live during simulation, while enforcing `MAX_STAGE_LOG_LINE_BYTES`
/// incrementally so unbounded single-line output can never allocate unbounded memory.
fn drain_lossy_lines<R: Read, F: FnMut(String)>(mut reader: R, mut on_line: F) {
    let mut buf = [0u8; 4096];
    let mut raw: Vec<u8> = Vec::new();
    let mut truncated = false;
    let mut prev_was_cr = false;

    let emit = |raw: &mut Vec<u8>, truncated: &mut bool, on_line: &mut F| {
        let mut s = String::from_utf8_lossy(raw).into_owned();
        if *truncated {
            s.push('…');
        }
        raw.clear();
        *truncated = false;
        on_line(s);
    };

    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                for &b in &buf[..n] {
                    if b == b'\n' {
                        if prev_was_cr {
                            prev_was_cr = false;
                            continue;
                        }
                        emit(&mut raw, &mut truncated, &mut on_line);
                    } else if b == b'\r' {
                        emit(&mut raw, &mut truncated, &mut on_line);
                        prev_was_cr = true;
                    } else {
                        prev_was_cr = false;
                        if raw.len() < MAX_STAGE_LOG_LINE_BYTES {
                            raw.push(b);
                        } else {
                            truncated = true;
                        }
                    }
                }
            }
            Err(_) => break,
        }
    }
    if !raw.is_empty() || truncated {
        emit(&mut raw, &mut truncated, &mut on_line);
    }
}

enum StageRunOutcome {
    Done(std::process::ExitStatus),
    Cancelled,
    Failed(String),
}

/// Maximum log lines retained in memory per stage run to prevent OOM on noisy/broken `simc`.
const MAX_STAGE_LOG_LINES: usize = 256;
/// Maximum byte length retained per log line.
const MAX_STAGE_LOG_LINE_BYTES: usize = 4096;

fn push_bounded_log_line(buf: &mut VecDeque<String>, mut line: String) {
    if line.len() > MAX_STAGE_LOG_LINE_BYTES {
        let mut cut = MAX_STAGE_LOG_LINE_BYTES;
        while cut > 0 && !line.is_char_boundary(cut) {
            cut -= 1;
        }
        line.truncate(cut);
        line.push('…');
    }
    if buf.len() >= MAX_STAGE_LOG_LINES {
        buf.pop_front();
    }
    buf.push_back(line);
}

#[allow(clippy::too_many_arguments)]
fn run_single_stage(
    simc_bin: &Path,
    args: &[String],
    stage_num: usize,
    total_stages: usize,
    stage_label: &str,
    started: Instant,
    state: &Arc<Mutex<RunnerChildState>>,
    log_lines: &mut Vec<String>,
    tx: &Sender<SimMsg>,
    ctx: &eframe::egui::Context,
) -> StageRunOutcome {
    let mut cmd = Command::new(simc_bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(crate::engine_mgr::CREATE_NO_WINDOW);
    }

    let (stdout, stderr) = match spawn_guarded(state, &mut cmd) {
        Ok(Some(pipes)) => pipes,
        Ok(None) => return StageRunOutcome::Cancelled,
        Err(e) => {
            return StageRunOutcome::Failed(format!(
                "failed to launch {}: {e}",
                simc_bin.display()
            ));
        }
    };

    let shared_log: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    let t_out = stdout.map(|out| {
        let sl = shared_log.clone();
        std::thread::spawn(move || {
            drain_lossy_lines(out, |line| {
                if let Ok(mut g) = sl.lock() {
                    push_bounded_log_line(&mut g, line);
                }
            });
        })
    });
    let t_err = stderr.map(|err| {
        let sl = shared_log.clone();
        std::thread::spawn(move || {
            drain_lossy_lines(err, |line| {
                if let Ok(mut g) = sl.lock() {
                    push_bounded_log_line(&mut g, line);
                }
            });
        })
    });

    let outcome = loop {
        enum PollStep {
            Exited(std::process::ExitStatus),
            Running,
            Cancelled,
            Err(String),
        }
        let step = {
            let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
            if g.cancelled {
                #[cfg(windows)]
                let _job = g.job.take();
                if let Some(mut c) = g.child.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                PollStep::Cancelled
            } else if let Some(c) = g.child.as_mut() {
                match c.try_wait() {
                    Ok(Some(st)) => {
                        g.child = None;
                        #[cfg(windows)]
                        let _job = g.job.take();
                        PollStep::Exited(st)
                    }
                    Ok(None) => PollStep::Running,
                    Err(e) => {
                        #[cfg(windows)]
                        let _job = g.job.take();
                        if let Some(mut c) = g.child.take() {
                            let _ = c.kill();
                            let _ = c.wait();
                        }
                        PollStep::Err(format!("wait simc error: {e}"))
                    }
                }
            } else {
                PollStep::Cancelled
            }
        };

        match step {
            PollStep::Exited(st) => break StageRunOutcome::Done(st),
            PollStep::Cancelled => break StageRunOutcome::Cancelled,
            PollStep::Err(e) => break StageRunOutcome::Failed(e),
            PollStep::Running => {
                let tail = shared_log
                    .lock()
                    .map(|g| {
                        let start = g.len().saturating_sub(40);
                        g.iter().skip(start).cloned().collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let _ = tx.send(SimMsg::Progress {
                    stage_idx: stage_num,
                    stage_total: total_stages,
                    stage_label: stage_label.to_string(),
                    elapsed_secs: started.elapsed().as_secs(),
                    log_tail: tail,
                });
                ctx.request_repaint();
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        }
    };

    // Do not block on pipe reader threads when cancelled (a grandchild may inherit stdio handles).
    if !matches!(outcome, StageRunOutcome::Cancelled) {
        if let Some(h) = t_out {
            let _ = h.join();
        }
        if let Some(h) = t_err {
            let _ = h.join();
        }
    }
    if let Ok(g) = shared_log.lock() {
        log_lines.extend(g.iter().cloned());
        if log_lines.len() > MAX_STAGE_LOG_LINES {
            let drop_n = log_lines.len() - MAX_STAGE_LOG_LINES;
            log_lines.drain(..drop_n);
        }
    }
    outcome
}

/// Publishes `.simc`, optional `_meta.json`, and all staged JSON outputs for a newly completed
/// local sim run. Rolls back every file written by this call if any step fails so partial or
/// orphaned run files are never left behind.
pub(crate) fn publish_sim_run(
    sims_dir: &Path,
    out_dir: &Path,
    run_id: &str,
    simc_body: &str,
    meta: &[GeneratedMetaEntry],
    staged_outputs: &BTreeMap<Tag, PathBuf>,
) -> Result<(), String> {
    let mut written: Vec<PathBuf> = Vec::new();
    let rollback = |paths: &[PathBuf]| {
        for p in paths.iter().rev() {
            let _ = fs::remove_file(p);
        }
    };

    let simc_dst = sims_dir.join(format!("{run_id}.simc"));
    if let Err(e) = write_atomic_bytes(&simc_dst, simc_body.as_bytes()) {
        return Err(format!("save .simc input: {e}"));
    }
    written.push(simc_dst);

    if !meta.is_empty() {
        let bytes = match serde_json::to_vec_pretty(meta) {
            Ok(b) => b,
            Err(e) => {
                rollback(&written);
                return Err(format!("serialize meta json: {e}"));
            }
        };
        let meta_dst = sims_dir.join(format!("{run_id}_meta.json"));
        if let Err(e) = write_atomic_bytes(&meta_dst, &bytes) {
            rollback(&written);
            return Err(format!("save meta json: {e}"));
        }
        written.push(meta_dst);
    }

    for (tag, src) in staged_outputs {
        let dst = out_dir.join(format!("{run_id}_{}.json", tag.code()));
        if let Err(e) = atomic_replace_file(src, &dst) {
            rollback(&written);
            return Err(format!("publish stage {}: {e}", dst.display()));
        }
        written.push(dst);
    }
    Ok(())
}

fn run_local_sim(
    req: SimRequest,
    state: &Arc<Mutex<RunnerChildState>>,
    tx: &Sender<SimMsg>,
    ctx: &eframe::egui::Context,
) {
    if let SpecSimSupport::UnsupportedHealer {
        spec_display,
        message,
    } = check_spec_sim_support(&req.parsed)
    {
        let _ = tx.send(SimMsg::Failed {
            message,
            details: format!(
                "Pre-flight spec guard blocked unsupported healer sim before spawning simc: {spec_display}"
            ),
        });
        return;
    }

    let class_slug = match req.parsed.class_slug() {
        Ok(s) => s,
        Err(e) => {
            let _ = tx.send(SimMsg::Failed {
                message: copy::ERR_INVALID_SIMC.into(),
                details: e,
            });
            return;
        }
    };
    let char_slug = match req.parsed.char_slug() {
        Ok(s) => s,
        Err(e) => {
            let _ = tx.send(SimMsg::Failed {
                message: copy::ERR_INVALID_SIMC.into(),
                details: e,
            });
            return;
        }
    };
    let stages = normalize_stages_for_class(&req.parsed.class_token, &req.stages);

    let rb_dir = req.root.join("shared").join("raidbots");
    let rb_opt = rb_dir
        .join("rb_equippable-items.json")
        .is_file()
        .then_some(rb_dir.as_path());
    let empty_item_meta = HashMap::new();
    let top_gear_item_meta_arc = if req.sim_type == SimType::TopGear {
        rb_opt.and_then(|dir| load_raidbots_item_meta_cached(dir).ok())
    } else {
        None
    };
    let top_gear_item_meta = top_gear_item_meta_arc
        .as_deref()
        .unwrap_or(&empty_item_meta);
    let mut generated = match generate_simc_input_with_meta(
        &req.parsed,
        req.sim_type,
        rb_opt,
        req.drop_ilvl,
        top_gear_item_meta,
    ) {
        Ok(g) => g,
        Err(e) => {
            let _ = tx.send(SimMsg::Failed {
                message: e.clone(),
                details: e,
            });
            return;
        }
    };

    let run_id = generate_run_id(req.sim_type);
    let sims_dir = req.root.join(&class_slug).join(&char_slug).join("sims");
    let out_dir = sims_dir.join("out");
    if let Err(e) = fs::create_dir_all(&out_dir) {
        let _ = tx.send(SimMsg::Failed {
            message: copy::ERR_SIM_PROCESS.into(),
            details: format!("create output dir {}: {e}", out_dir.display()),
        });
        return;
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let stage_seq = RUN_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let staging_dir = sims_dir.join(format!(".run-stage-{}-{nanos}-{stage_seq:x}", std::process::id()));
    if let Err(e) = fs::create_dir_all(&staging_dir) {
        let _ = tx.send(SimMsg::Failed {
            message: copy::ERR_SIM_PROCESS.into(),
            details: format!("create staging dir: {e}"),
        });
        return;
    }
    // Worker-only RAII cleanup: UI cancel never deletes staging out from under the worker.
    let _staging_guard = StagingDirGuard {
        path: staging_dir.clone(),
    };

    let input_path = staging_dir.join(format!("{run_id}.simc"));
    if let Err(e) = fs::write(&input_path, &generated.simc_body) {
        let _ = tx.send(SimMsg::Failed {
            message: copy::ERR_SIM_PROCESS.into(),
            details: format!("write input simc: {e}"),
        });
        return;
    }

    // Always use the trusted built-in DungeonRoute template rather than arbitrary workspace files.
    let route_file = if stages.contains(&Tag::Route) {
        let rf = staging_dir.join("route_stage.simc");
        let ilvl = req.parsed.avg_ilvl.unwrap_or(330).max(200);
        if let Err(e) = fs::write(&rf, default_route_simc(ilvl)) {
            let _ = tx.send(SimMsg::Failed {
                message: copy::ERR_SIM_PROCESS.into(),
                details: format!("write route stage: {e}"),
            });
            return;
        }
        Some(rf)
    } else {
        None
    };

    let started = Instant::now();
    let mut staged_outputs: BTreeMap<Tag, PathBuf> = BTreeMap::new();
    let mut log_lines: Vec<String> = vec![format!(
        "Prepared {} run ({} profileset{}, {} stage{})",
        req.sim_type.label(),
        generated.profileset_count,
        if generated.profileset_count == 1 { "" } else { "s" },
        stages.len(),
        if stages.len() == 1 { "" } else { "s" },
    )];
    let total_stages = stages.len();

    for (idx, &tag) in stages.iter().enumerate() {
        if is_cancelled(state) {
            let _ = tx.send(SimMsg::Cancelled);
            return;
        }
        let stage_num = idx + 1;
        let stage_label = tag.long().to_string();
        let _ = tx.send(SimMsg::Progress {
            stage_idx: stage_num,
            stage_total: total_stages,
            stage_label: stage_label.clone(),
            elapsed_secs: started.elapsed().as_secs(),
            log_tail: tail_lines(&log_lines, 40),
        });
        ctx.request_repaint();

        let json2_stage = staging_dir.join(format!("{run_id}_{}.json", tag.code()));
        let args = build_stage_args(
            &input_path,
            tag,
            route_file.as_deref(),
            &json2_stage,
            req.sim_type,
            &req.parsed.class_token,
        );
        match run_single_stage(
            &req.simc_bin,
            &args,
            stage_num,
            total_stages,
            &stage_label,
            started,
            state,
            &mut log_lines,
            tx,
            ctx,
        ) {
            StageRunOutcome::Cancelled => {
                let _ = tx.send(SimMsg::Cancelled);
                return;
            }
            StageRunOutcome::Failed(details) => {
                let _ = tx.send(SimMsg::Failed {
                    message: copy::ERR_SIM_PROCESS.into(),
                    details,
                });
                return;
            }
            StageRunOutcome::Done(st) => {
                if is_cancelled(state) {
                    let _ = tx.send(SimMsg::Cancelled);
                    return;
                }
                if !st.success() || !json2_stage.is_file() {
                    let details = format!(
                        "Stage {} ({}) exited with {st}\n{}",
                        tag.long(),
                        tag.code(),
                        tail_lines(&log_lines, 60).join("\n")
                    );
                    let _ = tx.send(SimMsg::Failed {
                        message: copy::ERR_SIM_PROCESS.into(),
                        details,
                    });
                    return;
                }
                if let Err(parse_err) = engine::simc_json::read_stage(&json2_stage) {
                    let details = format!(
                        "Stage {} ({}) produced invalid JSON2 output: {parse_err}\n{}",
                        tag.long(),
                        tag.code(),
                        tail_lines(&log_lines, 60).join("\n")
                    );
                    let _ = tx.send(SimMsg::Failed {
                        message: copy::ERR_SIM_PROCESS.into(),
                        details,
                    });
                    return;
                }
                staged_outputs.insert(tag, json2_stage);
            }
        }
    }

    // Top Gear Pass 2: combine top single-slot winners across distinct slots.
    let mut pass2_warning: Option<SimWarning> = None;
    if req.sim_type == SimType::TopGear && !is_cancelled(state) {
        let mut pass1_parsed = Vec::new();
        for (&tag, path) in &staged_outputs {
            if let Ok(st) = engine::simc_json::read_stage(path) {
                pass1_parsed.push((tag, st));
            }
        }
        if let Some(combo_gen) = build_top_gear_combo_pass_with_meta(
            &req.parsed,
            &generated.meta,
            &pass1_parsed,
            4,
            12,
            top_gear_item_meta,
        ) {
            log_lines.push(format!(
                "Pass 2: evaluating {} Top Gear multi-slot combination{}",
                combo_gen.profileset_count,
                if combo_gen.profileset_count == 1 { "" } else { "s" }
            ));
            let combo_input = staging_dir.join(format!("{run_id}_combos.simc"));
            if let Err(e) = fs::write(&combo_input, &combo_gen.simc_body) {
                log_lines.push(format!("Pass 2 skipped: write combo input failed: {e}"));
                pass2_warning = Some(SimWarning {
                    summary: "Top Gear Pass 2 (multi-slot combos) failed; saved single-slot Pass 1 results.".into(),
                    log_tail: tail_lines(&log_lines, 20),
                });
            } else {
                let mut combo_err: Option<String> = None;
                let mut combo_outputs: BTreeMap<Tag, PathBuf> = BTreeMap::new();
                for (idx, &tag) in stages.iter().enumerate() {
                    if is_cancelled(state) {
                        let _ = tx.send(SimMsg::Cancelled);
                        return;
                    }
                    let stage_num = idx + 1;
                    let stage_label = format!("{} (Pass 2: Combos)", tag.long());
                    let json2_combo =
                        staging_dir.join(format!("{run_id}_combo_{}.json", tag.code()));
                    let args = build_stage_args(
                        &combo_input,
                        tag,
                        route_file.as_deref(),
                        &json2_combo,
                        SimType::TopGear,
                        &req.parsed.class_token,
                    );
                    match run_single_stage(
                        &req.simc_bin,
                        &args,
                        stage_num,
                        total_stages,
                        &stage_label,
                        started,
                        state,
                        &mut log_lines,
                        tx,
                        ctx,
                    ) {
                        StageRunOutcome::Cancelled => {
                            let _ = tx.send(SimMsg::Cancelled);
                            return;
                        }
                        StageRunOutcome::Failed(details) => {
                            combo_err = Some(format!("Pass 2 {} failed: {details}", tag.long()));
                            break;
                        }
                        StageRunOutcome::Done(st) if st.success() && json2_combo.is_file() => {
                            combo_outputs.insert(tag, json2_combo);
                        }
                        StageRunOutcome::Done(st) => {
                            combo_err = Some(format!(
                                "Pass 2 {} exited with {st}",
                                tag.long()
                            ));
                            break;
                        }
                    }
                }
                if let Some(reason) = combo_err {
                    log_lines.push(reason);
                    pass2_warning = Some(SimWarning {
                        summary: "Top Gear Pass 2 (multi-slot combos) failed; saved single-slot Pass 1 results.".into(),
                        log_tail: tail_lines(&log_lines, 20),
                    });
                } else {
                    match merge_pass2_staged_outputs_cancellable(
                        &staging_dir,
                        &run_id,
                        &mut staged_outputs,
                        &combo_outputs,
                        || is_cancelled(state),
                    ) {
                        Pass2MergeResult::Merged => {
                            // Append Pass 2 combo profilesets into the published `.simc` input.
                            if let Some(pos) =
                                combo_gen.simc_body.find("# Nem Sim Coach — Top Gear (Pass 2")
                            {
                                generated.simc_body.push('\n');
                                generated.simc_body.push_str(&combo_gen.simc_body[pos..]);
                            }
                        }
                        Pass2MergeResult::Cancelled => {
                            let _ = tx.send(SimMsg::Cancelled);
                            return;
                        }
                        Pass2MergeResult::Failed(reason) => {
                            log_lines.push(format!("Pass 2 merge failed: {reason}"));
                            pass2_warning = Some(SimWarning {
                                summary: "Top Gear Pass 2 (multi-slot combos) failed to merge; saved single-slot Pass 1 results.".into(),
                                log_tail: tail_lines(&log_lines, 20),
                            });
                        }
                    }
                }
            }
        }
    }

    // Lock before publish: if cancelled, abort before writing any file; otherwise mark committing
    // so shutdown joins cleanly while publish completes or rolls back.
    let Some(_commit_guard) = try_begin_commit(state) else {
        let _ = tx.send(SimMsg::Cancelled);
        return;
    };

    if let Err(details) = publish_sim_run(
        &sims_dir,
        &out_dir,
        &run_id,
        &generated.simc_body,
        &generated.meta,
        &staged_outputs,
    ) {
        let _ = tx.send(SimMsg::Failed {
            message: copy::ERR_SIM_PROCESS.into(),
            details,
        });
        return;
    }

    let _ = tx.send(SimMsg::Completed {
        char_key: format!("{class_slug}/{char_slug}"),
        run_id,
        player: req.parsed.character_name,
        warning: pass2_warning,
    });
}

fn tail_lines(lines: &[String], max: usize) -> Vec<String> {
    let start = lines.len().saturating_sub(max);
    lines[start..].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn parses_valid_multi_class_simc_and_rejects_invalid() {
        let r = parse_simc_text(SAMPLE_ROGUE).unwrap();
        assert_eq!(r.class_token, "rogue");
        assert_eq!(r.class_display, "Rogue");
        assert_eq!(r.character_name, "Nemreaper");
        assert_eq!(r.spec, "subtlety");
        assert_eq!(r.level, Some(90));
        assert_eq!(r.equipped_count, 2);
        assert_eq!(r.avg_ilvl, Some(338));
        assert_eq!(r.bag_items.len(), 2);
        assert_eq!(r.bag_items[0].name.as_deref(), Some("Speakeasy Shroud"));
        assert_eq!(r.bag_items[0].ilevel, Some(328));

        let dk = parse_simc_text(
            "deathknight=\"Arthas\"\nlevel=90\nspec=unholy\nhead=,id=12345,ilevel=340\n",
        )
        .unwrap();
        assert_eq!(dk.class_display, "Death Knight");
        assert_eq!(dk.full_spec_display(), "Unholy Death Knight");

        let ev = parse_simc_text(
            "evoker=\"Scale\"\nlevel=90\nspec=augmentation\nneck=,id=99999,ilevel=330\n",
        )
        .unwrap();
        assert_eq!(ev.class_token, "evoker");
        assert_eq!(ev.char_slug().unwrap(), "augmentation_scale");

        assert_eq!(
            parse_simc_text("hello world not simc").unwrap_err(),
            copy::ERR_INVALID_SIMC
        );
        assert_eq!(parse_simc_text("").unwrap_err(), copy::ERR_INVALID_SIMC);
    }

    #[test]
    fn safe_slug_rejects_traversal_and_reserved_names() {
        assert_eq!(safe_slug("Nemreaper").unwrap(), "nemreaper");
        assert_eq!(safe_slug("Sub_Trickster-1").unwrap(), "sub_trickster_1");
        assert!(safe_slug("../escape").is_err());
        assert!(safe_slug("a/b").is_err());
        assert!(safe_slug("a\\b").is_err());
        assert!(safe_slug("C:evil").is_err());
        assert!(safe_slug("CON").is_err());
        assert!(safe_slug("nul").is_err());
        assert!(safe_slug("COM1").is_err());
        assert!(safe_slug("LPT9").is_err());
        assert!(safe_slug("   ").is_err());
    }

    #[test]
    fn generates_all_four_sim_modes_and_all_five_stage_commands() {
        let parsed = parse_simc_text(SAMPLE_ROGUE).unwrap();

        // Quick Sim
        let qs = generate_simc_input(&parsed, SimType::QuickSim, None, None).unwrap();
        assert_eq!(qs.profileset_count, 0);
        assert!(qs.simc_body.contains("rogue=\"Nemreaper\""));

        // Stat Weights
        let sw = generate_simc_input(&parsed, SimType::StatWeights, None, None).unwrap();
        assert!(sw.simc_body.contains("calculate_scale_factors=1"));

        // Top Gear (1 back + 1 ring tested in both finger1 & finger2 = 3 profilesets)
        let tg = generate_simc_input(&parsed, SimType::TopGear, None, None).unwrap();
        assert_eq!(tg.profileset_count, 3);
        assert!(tg.simc_body.contains("profileset.\"bag_back_0_Speakeasy_Shroud\"+=back="));
        assert!(tg.simc_body.contains("profileset.\"bag_finger1_1_Signet_of_Testing\"+=finger1="));
        assert!(tg.simc_body.contains("profileset.\"bag_finger2_1_Signet_of_Testing\"+=finger2="));
        assert!(tg.meta.iter().all(|m| m.owned));

        // Droptimizer with synthetic Raidbots data and chosen track/ilvl injection
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_dropgen_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(
            base.join("rb_instances.json"),
            r#"[{"id":-1,"name":"M+","type":"dungeon","encounters":[{"id":1030,"name":"Temple"}]},{"id":1030,"name":"Temple","type":"dungeon","encounters":[{"id":2144,"name":"Galvazzt"}]}]"#,
        )
        .unwrap();
        fs::write(
            base.join("rb_equippable-items.json"),
            r#"[{"id":158366,"name":"Charged Band","itemClass":4,"itemSubClass":0,"inventoryType":11,"stats":[{"id":32}],"sources":[{"instanceId":1030,"encounterId":2144},{"instanceId":-1,"encounterId":1030}]}]"#,
        )
        .unwrap();
        let dr = generate_simc_input(
            &parsed,
            SimType::Droptimizer,
            Some(&base),
            Some(DropTrack::Hero.default_ilvl()),
        )
        .unwrap();
        assert_eq!(dr.profileset_count, 2); // ring -> finger1 + finger2
        assert!(dr.simc_body.contains("id=158366,ilevel=328"));
        assert_eq!(dr.meta[0].ilvl, Some(328));
        assert_eq!(dr.meta[0].source, "M+");
        assert_eq!(dr.meta[0].boss, "Temple / Galvazzt");
        let _ = fs::remove_dir_all(&base);

        // Stage command args for all tags — Route still preserves mode-specific options!
        let inp = Path::new("in.simc");
        let out = Path::new("out.json");
        let rf = Path::new("route.simc");
        assert!(build_stage_args(inp, Tag::T1, None, out, SimType::TopGear, "rogue")
            .contains(&"desired_targets=1".to_string()));
        assert!(build_stage_args(inp, Tag::T2, None, out, SimType::TopGear, "rogue")
            .contains(&"desired_targets=2".to_string()));
        assert!(build_stage_args(inp, Tag::T3, None, out, SimType::TopGear, "rogue")
            .contains(&"desired_targets=3".to_string()));
        assert!(build_stage_args(inp, Tag::T5, None, out, SimType::TopGear, "rogue")
            .contains(&"desired_targets=5".to_string()));
        assert!(build_stage_args(inp, Tag::T8, None, out, SimType::TopGear, "rogue")
            .contains(&"desired_targets=8".to_string()));
        assert!(build_stage_args(inp, Tag::Slice, None, out, SimType::TopGear, "rogue")
            .contains(&"fight_style=DungeonSlice".to_string()));
        let rt_tg = build_stage_args(inp, Tag::Route, Some(rf), out, SimType::TopGear, "rogue");
        assert!(rt_tg.contains(&"route.simc".to_string()));
        assert!(rt_tg.contains(&"profileset_work_threads=2".to_string()));
        assert!(rt_tg.contains(&"target_error=0.3".to_string()));
        let rt_sw = build_stage_args(inp, Tag::Route, Some(rf), out, SimType::StatWeights, "rogue");
        assert!(rt_sw.contains(&"calculate_scale_factors=1".to_string()));
        assert!(rt_sw.contains(&"iterations=400".to_string()));
    }

    #[test]
    fn strict_allowlist_regeneration_blocks_malicious_simc_directives() {
        let hostile = "\u{FEFF}rogue=\"Nemreaper\"\n\
level=90\n\
race=night_elf\n\
region=us\n\
server=tichondrius\n\
role=attack\n\
spec=subtlety\n\
talents=CUQA5HmDzx68KWyrW\n\
professions=tailoring=44/enchanting=25\n\
renown=20\n\
position=back\n\
head=,id=271510,bonus_id=6652/12854,enchant_id=8017,gem_id=240900,ilevel=334,crafted_stats=49/40,crafting_quality=5,drop_level=90,context=16\n\
/etc/passwd\n\
C:\\Windows\\win.ini\n\
input=evil.simc\n\
reforge_plot_output_file=pwn.csv\n\
save_raid_summary=1\n\
hosted_html=pwn.html\n\
html=pwn.html\n\
json=pwn.json\n\
json2=pwn2.json\n\
output=pwn.txt\n\
save=pwn.simc\n\
save_profiles=pwn_prof.simc\n\
ptr=1\n\
$(evil_template)\n\
level=90 input=smuggled.simc\n\
neck=,id=999999 html=smuggled.html\n\
warrior=\"SecondActor\"\n\
chest=,id=111111,unknown_directive=bad,bonus_id=6652\n";

        let clean = sanitize_simc_profile(hostile).unwrap();
        // Leading BOM stripped and valid single-actor fields round-tripped cleanly
        assert!(!clean.starts_with('\u{FEFF}'));
        assert!(clean.contains("rogue=\"Nemreaper\"\n"));
        assert!(clean.contains("level=90\n"));
        assert!(clean.contains("race=night_elf\n"));
        assert!(clean.contains("region=us\n"));
        assert!(clean.contains("server=tichondrius\n"));
        assert!(clean.contains("role=attack\n"));
        assert!(clean.contains("spec=subtlety\n"));
        assert!(clean.contains("talents=CUQA5HmDzx68KWyrW\n"));
        assert!(clean.contains("professions=tailoring=44/enchanting=25\n"));
        assert!(clean.contains("renown=20\n"));
        assert!(clean.contains("position=back\n"));
        assert!(clean.contains("head=,id=271510,bonus_id=6652/12854,enchant_id=8017,gem_id=240900,ilevel=334,crafted_stats=49/40,crafting_quality=5,drop_level=90,context=16\n"));
        assert!(clean.contains("chest=,id=111111,bonus_id=6652\n"));

        // Every single disallowed/malicious line or smuggled token is completely absent
        for forbidden in [
            "/etc/passwd",
            "win.ini",
            "input=",
            "reforge_plot_output_file",
            "save_raid_summary",
            "hosted_html",
            "html=",
            "json=",
            "json2=",
            "output=",
            "save=",
            "save_profiles",
            "ptr=",
            "$(",
            "smuggled",
            "SecondActor",
            "warrior=",
            "unknown_directive",
        ] {
            assert!(
                !clean.contains(forbidden),
                "regenerated .simc leaked forbidden token '{forbidden}':\n{clean}"
            );
        }
    }

    #[test]
    fn top_gear_pass2_builds_winning_slot_combos_and_merges_json() {
        let parsed = parse_simc_text(SAMPLE_ROGUE).unwrap();
        let pass1 = generate_simc_input(&parsed, SimType::TopGear, None, None).unwrap();
        let stage = engine::simc_json::parse_stage(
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

        // Notice bag item #1 (Signet of Testing) won in both finger1 and finger2 — Pass 2 must
        // NOT equip the same physical ring in both slots, only combine back + finger1!
        let pass2 =
            build_top_gear_combo_pass(&parsed, &pass1.meta, &[(Tag::T1, stage)], 4, 12, None)
                .expect("expected Pass 2 combo");
        assert_eq!(pass2.profileset_count, 1);
        assert!(pass2.simc_body.contains("profileset.\"combo_1_back_finger1\"+=back=,id=251132"));
        assert!(pass2.simc_body.contains("profileset.\"combo_1_back_finger1\"+=finger1=,id=251136"));
        assert!(!pass2.simc_body.contains("+=finger2="));

        // JSON merge appends Pass 2 combo results into Pass 1 JSON cleanly
        let base_json = r#"{"sim":{"profilesets":{"results":[{"name":"bag_back_0_Speakeasy_Shroud","mean":102500.0}]}}}"#;
        let extra_json = r#"{"sim":{"profilesets":{"results":[{"name":"combo_1_back_finger1","mean":104500.0}]}}}"#;
        let merged = merge_stage_json_profilesets(base_json, extra_json).unwrap();
        let v: serde_json::Value = serde_json::from_str(&merged).unwrap();
        let arr = v.pointer("/sim/profilesets/results").unwrap().as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[1]["name"], "combo_1_back_finger1");
    }

    #[test]
    fn guarded_spawn_and_cancel_eliminates_orphan_race() {
        // 1. Pre-cancelled state must never spawn a child process.
        let state = Arc::new(Mutex::new(RunnerChildState::default()));
        cancel_and_reap(&state);
        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.args(["/C", "echo should_not_run"]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", "echo should_not_run"]);
            c
        };
        assert!(spawn_guarded(&state, &mut cmd).unwrap().is_none());
        assert!(state.lock().unwrap().child.is_none());

        // 2. Concurrent cancel raced against guarded spawn always leaves child = None and reaped.
        for _ in 0..4 {
            let st = Arc::new(Mutex::new(RunnerChildState::default()));
            let st_spawn = st.clone();
            let h = std::thread::spawn(move || {
                let mut cmd = if cfg!(windows) {
                    let mut c = Command::new("ping");
                    c.args(["-n", "6", "127.0.0.1"]);
                    #[cfg(windows)]
                    {
                        use std::os::windows::process::CommandExt;
                        c.creation_flags(crate::engine_mgr::CREATE_NO_WINDOW);
                    }
                    c
                } else {
                    let mut c = Command::new("sleep");
                    c.arg("6");
                    c
                };
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                let _ = spawn_guarded(&st_spawn, &mut cmd);
            });
            std::thread::sleep(std::time::Duration::from_millis(15));
            cancel_and_reap(&st);
            h.join().unwrap();
            // After both threads finish, cancel_and_reap guarantees no live child remains.
            let g = st.lock().unwrap();
            assert!(g.cancelled);
            assert!(g.child.is_none());
        }
    }

    #[test]
    fn droptimizer_sanitizes_item_name_and_source_comments_to_single_line() {
        let parsed = parse_simc_text(SAMPLE_ROGUE).unwrap();
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_drop_sanitize_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        fs::write(
            base.join("rb_instances.json"),
            r#"[{"id":2001,"name":"Evil Raid\r\ninput=evil.simc\nhtml=raid_pwn.html","type":"raid","encounters":[{"id":3001,"name":"Boss\noutput=boss.txt"}]}]"#,
        )
        .unwrap();
        fs::write(
            base.join("rb_equippable-items.json"),
            r#"[{"id":258001,"name":"Injected Band\nhtml=evil.html\r\ninput=evil.simc","itemClass":4,"itemSubClass":0,"inventoryType":11,"stats":[{"id":32}],"sources":[{"instanceId":2001,"encounterId":3001}]}]"#,
        )
        .unwrap();

        let dr = generate_simc_input(&parsed, SimType::Droptimizer, Some(&base), Some(334))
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
        assert!(
            dr.simc_body
                .lines()
                .any(|l| l.starts_with("# Injected Bandhtml=evil.htmlinput=evil.simc (Evil Raidinput=evil.simchtml=raid_pwn.html)")),
            "expected sanitized single-line comment in:\n{}",
            dr.simc_body
        );
        assert!(
            dr.simc_body
                .contains("profileset.\"drop_finger1_258001_Injected_Band_html_evil_html\"+=finger1=,id=258001,ilevel=334")
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn local_run_ids_are_unique_within_same_second() {
        let a = generate_run_id(SimType::TopGear);
        let b = generate_run_id(SimType::TopGear);
        assert_ne!(a, b);
        assert!(a.starts_with("local_topgear_"));
        assert!(safe_slug(&a).is_ok());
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
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_s2_enchants_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(
            base.join("rb_instances.json"),
            r#"[{"id":2001,"name":"Test Raid","type":"raid","encounters":[{"id":3001,"name":"Boss"}]}]"#,
        )
        .unwrap();
        fs::write(
            base.join("rb_equippable-items.json"),
            r#"[
                {"id":300001,"name":"Plain Helm","itemClass":4,"itemSubClass":2,"inventoryType":1,"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":300002,"name":"Drop Chest","itemClass":4,"itemSubClass":2,"inventoryType":5,"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":300003,"name":"Unsocketed Ring","itemClass":4,"itemSubClass":0,"inventoryType":11,"stats":[{"id":32}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":300004,"name":"Socketed Ring","itemClass":4,"itemSubClass":0,"inventoryType":11,"hasSockets":true,"socketInfo":{"sockets":[{"type":"PRISMATIC"}]},"stats":[{"id":32}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":300005,"name":"Drop Dagger","itemClass":2,"itemSubClass":15,"inventoryType":13,"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]}
            ]"#,
        )
        .unwrap();

        let dr = generate_simc_input(&parsed, SimType::Droptimizer, Some(&base), Some(334))
            .expect("droptimizer generation should succeed");

        // Unenchanted head stays bare.
        assert!(
            dr.simc_body
                .contains("profileset.\"drop_head_300001_Plain_Helm\"+=head=,id=300001,ilevel=334\n"),
            "unenchanted head should remain bare:\n{}",
            dr.simc_body
        );
        // Chest carries enchant_id=7364.
        assert!(
            dr.simc_body.contains(
                "profileset.\"drop_chest_300002_Drop_Chest\"+=chest=,id=300002,ilevel=334,enchant_id=7364\n"
            ),
            "chest should carry enchant_id:\n{}",
            dr.simc_body
        );
        // Unsocketed ring in finger1 carries enchant_id=7340, NO gem_id; finger2 stays bare.
        assert!(
            dr.simc_body.contains(
                "profileset.\"drop_finger1_300003_Unsocketed_Ring\"+=finger1=,id=300003,ilevel=334,enchant_id=7340\n"
            ),
            "unsocketed ring in finger1 must carry enchant_id without gem_id:\n{}",
            dr.simc_body
        );
        assert!(
            dr.simc_body.contains(
                "profileset.\"drop_finger2_300003_Unsocketed_Ring\"+=finger2=,id=300003,ilevel=334\n"
            ),
            "unenchanted finger2 should stay bare:\n{}",
            dr.simc_body
        );
        // Socketed ring (1 socket) in finger1 carries enchant_id=7340 AND only 1 gem_id=240983.
        assert!(
            dr.simc_body.contains(
                "profileset.\"drop_finger1_300004_Socketed_Ring\"+=finger1=,id=300004,ilevel=334,enchant_id=7340,gem_id=240983\n"
            ),
            "socketed ring in finger1 should carry enchant_id and 1 gem_id:\n{}",
            dr.simc_body
        );
        // Main hand carries enchant_id=7451; unenchanted off_hand stays bare.
        assert!(
            dr.simc_body.contains(
                "profileset.\"drop_main_hand_300005_Drop_Dagger\"+=main_hand=,id=300005,ilevel=334,enchant_id=7451\n"
            ),
            "main_hand should carry enchant_id:\n{}",
            dr.simc_body
        );
        assert!(
            dr.simc_body.contains(
                "profileset.\"drop_off_hand_300005_Drop_Dagger\"+=off_hand=,id=300005,ilevel=334\n"
            ),
            "unenchanted off_hand should stay bare:\n{}",
            dr.simc_body
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn s3_blocks_duplicate_rings_and_trinkets_across_paired_slots_while_allowing_own_slot_upgrade() {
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

        // 1. Top Gear Pass 1: trinket 2002 is equipped in trinket2 -> must NOT be placed in trinket1,
        //    MUST still be placed in trinket2 (higher ilvl replacement in its own slot).
        let tg = generate_simc_input(&parsed, SimType::TopGear, None, None).unwrap();
        assert!(
            !tg.simc_body.contains("+=trinket1=,id=2002"),
            "Top Gear must not duplicate equipped trinket2 in trinket1:\n{}",
            tg.simc_body
        );
        assert!(
            tg.simc_body.contains("+=trinket2=,id=2002,ilevel=334"),
            "Top Gear must allow upgrading trinket2 in its own slot:\n{}",
            tg.simc_body
        );

        // 2. Top Gear Pass 2 combo: two different bag indices holding the same item_id (1003)
        //    must NEVER be combined into finger1 + finger2 simultaneously.
        let stage = engine::simc_json::parse_stage(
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
        let pass2 =
            build_top_gear_combo_pass(&parsed, &tg.meta, &[(Tag::T1, stage)], 4, 12, None)
                .expect("expected combo with back + finger1");
        assert!(pass2.simc_body.contains("+=finger1=,id=1003"));
        assert!(
            !pass2.simc_body.contains("+=finger2=,id=1003"),
            "Pass 2 combo must not put same item_id 1003 in both rings:\n{}",
            pass2.simc_body
        );
        assert!(pass2.simc_body.contains("+=back=,id=3001"));

        // 3. Droptimizer: equipped trinket2=2002 must not generate trinket1=2002,
        //    but MUST generate trinket2=2002 at higher target ilvl.
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_s3_drop_dedupe_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(
            base.join("rb_instances.json"),
            r#"[{"id":2001,"name":"Test Raid","type":"raid","encounters":[{"id":3001,"name":"Boss"}]}]"#,
        )
        .unwrap();
        fs::write(
            base.join("rb_equippable-items.json"),
            r#"[{"id":2002,"name":"Equipped Trinket X","itemClass":4,"itemSubClass":0,"inventoryType":12,"specs":[261],"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]}]"#,
        )
        .unwrap();
        let dr = generate_simc_input(&parsed, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        assert_eq!(dr.profileset_count, 1);
        assert!(!dr.simc_body.contains("+=trinket1=,id=2002"));
        assert!(dr.simc_body.contains("+=trinket2=,id=2002,ilevel=334"));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn s4_non_latin_and_accented_names_parse_and_do_not_collide_while_ascii_is_unchanged() {
        // Pure ASCII slugs stay 100% identical.
        assert_eq!(safe_slug("Nemreaper").unwrap(), "nemreaper");
        assert_eq!(safe_slug("Sub_Trickster-1").unwrap(), "sub_trickster_1");
        assert_eq!(safe_slug("frost_Nemreaper").unwrap(), "frost_nemreaper");

        // Cyrillic, Hangul, Chinese, and accented names produce valid distinct slugs.
        let cyr_a = safe_slug("Артас").unwrap();
        let cyr_b = safe_slug("Сильвана").unwrap();
        let kor_a = safe_slug("아서스").unwrap();
        let kor_b = safe_slug("실바나스").unwrap();
        let zh = safe_slug("暗影猎手").unwrap();
        let acc_a = safe_slug("José").unwrap();
        let acc_b = safe_slug("Jösé").unwrap();
        let plain = safe_slug("Jose").unwrap();
        assert_ne!(cyr_a, cyr_b);
        assert_ne!(kor_a, kor_b);
        assert_ne!(cyr_a, kor_a);
        assert_ne!(cyr_a, zh);
        assert_ne!(acc_a, acc_b);
        assert_ne!(acc_a, plain);
        assert_eq!(plain, "jose");

        // Prefix + non-Latin names do not collapse to just the spec prefix.
        let frost_a = safe_slug("frost_Артас").unwrap();
        let frost_b = safe_slug("frost_Сильвана").unwrap();
        assert!(frost_a.starts_with("frost_"));
        assert!(frost_b.starts_with("frost_"));
        assert_ne!(frost_a, frost_b);
        assert_ne!(frost_a, "frost");

        // Full /simc profiles with Cyrillic and Hangul names parse cleanly.
        let p_cyr = parse_simc_text(
            "deathknight=\"Артас\"\nlevel=90\nspec=frost\nhead=,id=12345,ilevel=334\n",
        )
        .unwrap();
        assert_eq!(p_cyr.character_name, "Артас");
        let p_kor = parse_simc_text(
            "deathknight=\"아서스\"\nlevel=90\nspec=frost\nhead=,id=12345,ilevel=334\n",
        )
        .unwrap();
        assert_eq!(p_kor.character_name, "아서스");
        assert_ne!(p_cyr.char_slug().unwrap(), p_kor.char_slug().unwrap());
    }

    #[test]
    fn s6_devourer_demon_hunter_uses_intellect_not_agility() {
        let dev_stats = spec_primary_stats("demonhunter", "devourer");
        assert!(dev_stats.contains(&5), "Devourer DH must accept Intellect (5)");
        assert!(!dev_stats.contains(&3), "Devourer DH must not accept Agility (3)");

        let havoc_stats = spec_primary_stats("demonhunter", "havoc");
        assert!(havoc_stats.contains(&3));
        assert!(!havoc_stats.contains(&5));

        let parsed = parse_simc_text(
            "demonhunter=\"Voidblade\"\nlevel=90\nspec=devourer\nhead=,id=100,ilevel=330\n",
        )
        .unwrap();
        assert_eq!(parsed.full_spec_display(), "Devourer Demon Hunter");
        assert_eq!(engine::ksl::spec_id(&parsed.full_spec_display()), Some(1480));

        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_s6_devourer_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(
            base.join("rb_instances.json"),
            r#"[{"id":2001,"name":"Test Raid","type":"raid","encounters":[{"id":3001,"name":"Boss"}]}]"#,
        )
        .unwrap();
        fs::write(
            base.join("rb_equippable-items.json"),
            r#"[
                {"id":400001,"name":"Void Int Trinket","itemClass":4,"itemSubClass":0,"inventoryType":12,"specs":[1480],"stats":[{"id":5}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":400002,"name":"Agi Only Trinket","itemClass":4,"itemSubClass":0,"inventoryType":12,"specs":[577],"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":400003,"name":"Int Leather Helm","itemClass":4,"itemSubClass":2,"inventoryType":1,"stats":[{"id":5}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":400004,"name":"Agi Only Leather Helm","itemClass":4,"itemSubClass":2,"inventoryType":1,"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]}
            ]"#,
        )
        .unwrap();
        let dr = generate_simc_input(&parsed, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        assert!(dr.simc_body.contains("id=400001"), "Devourer should get spec 1480 trinket");
        assert!(!dr.simc_body.contains("id=400002"), "Devourer should skip Havoc-only trinket");
        assert!(dr.simc_body.contains("id=400003"), "Devourer should get Intellect leather");
        assert!(!dr.simc_body.contains("id=400004"), "Devourer should skip Agility-only leather");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn s7_droptimizer_handles_shields_caster_offhands_dual_wield_and_2h_offhand_clear() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_s7_weapons_offhands_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(
            base.join("rb_instances.json"),
            r#"[{"id":2001,"name":"Test Raid","type":"raid","encounters":[{"id":3001,"name":"Boss"}]}]"#,
        )
        .unwrap();
        fs::write(
            base.join("rb_equippable-items.json"),
            r#"[
                {"id":500001,"name":"Aegis Shield","itemClass":4,"itemSubClass":6,"inventoryType":14,"stats":[{"id":4},{"id":5}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":500002,"name":"Arcane Tome","itemClass":4,"itemSubClass":0,"inventoryType":23,"stats":[{"id":5}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":500003,"name":"Shadow Dagger","itemClass":2,"itemSubClass":15,"inventoryType":13,"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":500004,"name":"Offhand Fang","itemClass":2,"itemSubClass":15,"inventoryType":22,"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":500005,"name":"Great Staff","itemClass":2,"itemSubClass":10,"inventoryType":17,"stats":[{"id":5}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":500006,"name":"Titan Greatsword","itemClass":2,"itemSubClass":8,"inventoryType":17,"stats":[{"id":4}],"sources":[{"instanceId":2001,"encounterId":3001}]}
            ]"#,
        )
        .unwrap();

        // 1. Protection Warrior gets Shield in off_hand, not caster Tome.
        let prot = parse_simc_text(
            "warrior=\"Tank\"\nlevel=90\nspec=protection\nmain_hand=,id=10,ilevel=330\noff_hand=,id=11,ilevel=330\n",
        )
        .unwrap();
        let dr_prot = generate_simc_input(&prot, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        assert!(dr_prot.simc_body.contains("+=off_hand=,id=500001,ilevel=334"));
        assert!(!dr_prot.simc_body.contains("id=500002"));

        // 2. Caster (Arcane Mage) gets Arcane Tome in off_hand AND Great Staff clears off_hand=empty.
        let mage = parse_simc_text(
            "mage=\"Wiz\"\nlevel=90\nspec=arcane\nmain_hand=,id=20,ilevel=330\noff_hand=,id=21,ilevel=330\n",
        )
        .unwrap();
        let dr_mage = generate_simc_input(&mage, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        assert!(dr_mage.simc_body.contains("+=off_hand=,id=500002,ilevel=334"));
        assert!(!dr_mage.simc_body.contains("id=500001"));
        assert!(dr_mage.simc_body.contains("+=main_hand=,id=500005,ilevel=334\n"));
        assert!(dr_mage.simc_body.contains("profileset.\"drop_main_hand_500005_Great_Staff\"+=off_hand=empty\n"));

        // 3. Rogue gets 1H dagger in BOTH main_hand and off_hand, plus inv 22 off-hand dagger in off_hand.
        let rogue = parse_simc_text(
            "rogue=\"Stab\"\nlevel=90\nspec=subtlety\nmain_hand=,id=30,ilevel=330\noff_hand=,id=31,ilevel=330\n",
        )
        .unwrap();
        let dr_rogue = generate_simc_input(&rogue, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        assert!(dr_rogue.simc_body.contains("+=main_hand=,id=500003,ilevel=334"));
        assert!(dr_rogue.simc_body.contains("+=off_hand=,id=500003,ilevel=334"));
        assert!(dr_rogue.simc_body.contains("+=off_hand=,id=500004,ilevel=334"));
        assert!(!dr_rogue.simc_body.contains("+=main_hand=,id=500004"));

        // 4. 2H spec (Arms Warrior) clears off_hand=empty, whereas Fury Warrior keeps off_hand and tries both hands.
        let arms = parse_simc_text(
            "warrior=\"ArmsGuy\"\nlevel=90\nspec=arms\nmain_hand=,id=40,ilevel=330\n",
        )
        .unwrap();
        let dr_arms = generate_simc_input(&arms, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        assert!(dr_arms.simc_body.contains("+=main_hand=,id=500006,ilevel=334\n"));
        assert!(dr_arms.simc_body.contains("profileset.\"drop_main_hand_500006_Titan_Greatsword\"+=off_hand=empty\n"));
        assert!(!dr_arms.simc_body.contains("+=off_hand=,id=500006"));

        let fury = parse_simc_text(
            "warrior=\"FuryGuy\"\nlevel=90\nspec=fury\nmain_hand=,id=40,ilevel=330\noff_hand=,id=41,ilevel=330\n",
        )
        .unwrap();
        let dr_fury = generate_simc_input(&fury, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        assert!(dr_fury.simc_body.contains("+=main_hand=,id=500006,ilevel=334\n"));
        assert!(dr_fury.simc_body.contains("+=off_hand=,id=500006,ilevel=334\n"));
        assert!(!dr_fury.simc_body.contains("off_hand=empty"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn s7_f1_skips_offhand_candidates_when_2h_equipped_and_keeps_1h_oh_and_fury() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_s7_f1_2h_guard_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(
            base.join("rb_instances.json"),
            r#"[{"id":2001,"name":"Test Raid","type":"raid","encounters":[{"id":3001,"name":"Boss"}]}]"#,
        )
        .unwrap();
        // Includes both current-season drops AND older/crafted weapons (empty sources) so
        // main_hand lookup verifies inventoryType across the full Raidbots item table.
        fs::write(
            base.join("rb_equippable-items.json"),
            r#"[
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

        // 1. Staff Frost Mage (known 2H staff equipped, no off-hand): must NOT generate Luminescent Sprout off-hand.
        let staff_mage = parse_simc_text(
            "mage=\"Frosty\"\nlevel=90\nspec=frost\nmain_hand=,id=600003,ilevel=330\n",
        )
        .unwrap();
        let dr_mage = generate_simc_input(&staff_mage, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        assert!(
            !dr_mage.simc_body.contains("+=off_hand=,id=251191"),
            "Staff Frost Mage must not combine 2H staff with off-hand:\n{}",
            dr_mage.simc_body
        );
        assert!(
            dr_mage.simc_body.contains("+=main_hand=,id=600002,ilevel=334\n"),
            "Staff Frost Mage must still get 2H staff upgrades:\n{}",
            dr_mage.simc_body
        );

        // 2. 2H Windwalker Monk (2H polearm equipped, no off-hand): must NOT generate 1H off_hand candidates.
        let ww_2h = parse_simc_text(
            "monk=\"Punchy\"\nlevel=90\nspec=windwalker\nmain_hand=,id=600004,ilevel=330\n",
        )
        .unwrap();
        let dr_ww = generate_simc_input(&ww_2h, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        assert!(
            !dr_ww.simc_body.contains("+=off_hand=,id=")
                && !dr_ww.meta.iter().any(|m| m.slot == "off_hand"),
            "2H Windwalker must not generate 1H off_hand candidates:\n{}",
            dr_ww.simc_body
        );
        assert!(dr_ww.simc_body.contains("+=main_hand=,id=600005,ilevel=334"));

        // 3. 2H Frost Death Knight (2H greatsword equipped, no off-hand): must NOT generate 1H off_hand candidates.
        let dk_2h = parse_simc_text(
            "deathknight=\"Arthas\"\nlevel=90\nspec=frost\nmain_hand=,id=600006,ilevel=330\n",
        )
        .unwrap();
        let dr_dk = generate_simc_input(&dk_2h, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        assert!(
            !dr_dk.simc_body.contains("+=off_hand=,id=")
                && !dr_dk.meta.iter().any(|m| m.slot == "off_hand"),
            "2H Frost DK must not generate 1H off_hand candidates:\n{}",
            dr_dk.simc_body
        );
        assert!(dr_dk.simc_body.contains("+=main_hand=,id=600007,ilevel=334"));
        assert!(dr_dk.simc_body.contains("+=main_hand=,id=600006,ilevel=334"));

        // 4. Unknown/crafted 2H weapon ID (not in Raidbots data) with empty off_hand: safely skips off_hand candidates.
        let unknown_mh_mage = parse_simc_text(
            "mage=\"Crafted\"\nlevel=90\nspec=frost\nmain_hand=,id=999999,ilevel=330\n",
        )
        .unwrap();
        let dr_unk = generate_simc_input(&unknown_mh_mage, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        assert!(
            !dr_unk.simc_body.contains("+=off_hand=,id=")
                && !dr_unk.meta.iter().any(|m| m.slot == "off_hand"),
            "Unknown main_hand with empty off_hand must conservatively skip off_hand drops:\n{}",
            dr_unk.simc_body
        );

        let unknown_mh_dk = parse_simc_text(
            "deathknight=\"CraftedDK\"\nlevel=90\nspec=frost\nmain_hand=,id=999998,ilevel=330\n",
        )
        .unwrap();
        let dr_unk_dk = generate_simc_input(&unknown_mh_dk, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        assert!(
            !dr_unk_dk.simc_body.contains("+=off_hand=,id=")
                && !dr_unk_dk.meta.iter().any(|m| m.slot == "off_hand")
        );

        // 5. Dual-wield Frost DK (1H + 1H equipped) and confirmed-1H Frost DK still generate off_hand candidates.
        let dk_dw = parse_simc_text(
            "deathknight=\"DualDK\"\nlevel=90\nspec=frost\nmain_hand=,id=999997,ilevel=330\noff_hand=,id=999996,ilevel=330\n",
        )
        .unwrap();
        let dr_dk_dw = generate_simc_input(&dk_dw, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        assert!(dr_dk_dw.simc_body.contains("+=main_hand=,id=600007,ilevel=334"));
        assert!(dr_dk_dw.simc_body.contains("+=off_hand=,id=600007,ilevel=334"));

        let dk_confirmed_1h = parse_simc_text(
            "deathknight=\"OneHandDK\"\nlevel=90\nspec=frost\nmain_hand=,id=600007,ilevel=330\n",
        )
        .unwrap();
        let dr_dk_1h = generate_simc_input(&dk_confirmed_1h, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        assert!(dr_dk_1h.simc_body.contains("+=off_hand=,id=600007,ilevel=334"));

        // 6. 1H + Off-hand caster, Prot Warrior with 1H + Shield, and Fury Warrior (even without off_hand) still get off_hand candidates.
        let caster_1h_oh = parse_simc_text(
            "mage=\"WandMage\"\nlevel=90\nspec=frost\nmain_hand=,id=999995,ilevel=330\noff_hand=,id=999994,ilevel=330\n",
        )
        .unwrap();
        let dr_caster_oh = generate_simc_input(&caster_1h_oh, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        assert!(dr_caster_oh.simc_body.contains("+=off_hand=,id=251191,ilevel=334"));

        let prot = parse_simc_text(
            "warrior=\"Tank\"\nlevel=90\nspec=protection\nmain_hand=,id=999993,ilevel=330\noff_hand=,id=999992,ilevel=330\n",
        )
        .unwrap();
        let dr_prot = generate_simc_input(&prot, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        assert!(dr_prot.simc_body.contains("+=off_hand=,id=600001,ilevel=334"));

        let fury_2h_no_oh = parse_simc_text(
            "warrior=\"Fury\"\nlevel=90\nspec=fury\nmain_hand=,id=600006,ilevel=330\n",
        )
        .unwrap();
        let dr_fury = generate_simc_input(&fury_2h_no_oh, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        assert!(dr_fury.simc_body.contains("+=main_hand=,id=600006,ilevel=334"));
        assert!(dr_fury.simc_body.contains("+=off_hand=,id=600006,ilevel=334"));
        assert!(!dr_fury.simc_body.contains("off_hand=empty"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn s12_lossy_line_reader_keeps_lines_after_invalid_utf8_bytes() {
        let data: &[u8] = b"first valid line\nbad \xff\xfe bytes\r\nthird valid line\nfourth without newline";
        let mut lines = Vec::new();
        drain_lossy_lines(data, |l| lines.push(l));
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], "first valid line");
        assert!(lines[1].starts_with("bad "));
        assert!(lines[1].contains('\u{FFFD}'));
        assert!(lines[1].ends_with(" bytes"));
        assert_eq!(lines[2], "third valid line");
        assert_eq!(lines[3], "fourth without newline");
    }

    #[test]
    fn sim1_top_gear_pass1_and_pass2_enforce_2h_offhand_legality() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_sim1_top_gear_2h_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(
            base.join("rb_equippable-items.json"),
            r#"[
                {"id":700001,"name":"Frost 1H MH","itemClass":2,"itemSubClass":7,"inventoryType":13},
                {"id":700002,"name":"Frost 1H OH","itemClass":2,"itemSubClass":7,"inventoryType":13},
                {"id":700003,"name":"Frost 2H Greatsword","itemClass":2,"itemSubClass":8,"inventoryType":17},
                {"id":700004,"name":"Caster Wand","itemClass":2,"itemSubClass":19,"inventoryType":26},
                {"id":700005,"name":"Caster Offhand","itemClass":4,"itemSubClass":0,"inventoryType":23},
                {"id":700006,"name":"Caster Great Staff","itemClass":2,"itemSubClass":10,"inventoryType":17},
                {"id":700007,"name":"Caster Bag Offhand","itemClass":4,"itemSubClass":0,"inventoryType":23},
                {"id":700008,"name":"Caster Bag Chest","itemClass":4,"itemSubClass":1,"inventoryType":5}
            ]"#,
        )
        .unwrap();

        // 1. Frost DK equipped with DW 1H+1H swapping to bag 2H must emit off_hand=empty.
        let dk_dw = parse_simc_text(
            "deathknight=\"Arthas\"\nlevel=90\nspec=frost\n\
             main_hand=,id=700001,ilevel=330\n\
             off_hand=,id=700002,ilevel=330\n\
             # Frost 2H Greatsword (334)\n\
             # main_hand=,id=700003,ilevel=334\n",
        )
        .unwrap();
        let tg_dk = generate_simc_input(&dk_dw, SimType::TopGear, Some(&base), None).unwrap();
        assert_eq!(tg_dk.profileset_count, 1);
        assert!(tg_dk.simc_body.contains("+=main_hand=,id=700003,ilevel=334\n"));
        assert!(
            tg_dk
                .simc_body
                .contains("profileset.\"bag_main_hand_0_Frost_2H_Greatsword\"+=off_hand=empty\n"),
            "Frost DK 2H bag swap must clear off_hand:\n{}",
            tg_dk.simc_body
        );

        // 2. Frost DK equipped with 2H must skip bag off_hand swap in Top Gear Pass 1.
        let dk_2h = parse_simc_text(
            "deathknight=\"TwoHandDK\"\nlevel=90\nspec=frost\n\
             main_hand=,id=700003,ilevel=334\n\
             # Frost 1H OH (334)\n\
             # off_hand=,id=700002,ilevel=334\n",
        )
        .unwrap();
        let tg_dk_2h = generate_simc_input(&dk_2h, SimType::TopGear, Some(&base), None).unwrap();
        assert_eq!(
            tg_dk_2h.profileset_count, 0,
            "2H Frost DK must skip bag off_hand swap:\n{}",
            tg_dk_2h.simc_body
        );

        // 3. Mage equipped with 1H Wand + OH has winning bag 2H Staff, bag OH, and bag Chest.
        //    Pass 2 must REJECT (2H Staff + bag OH), emit (2H Staff + Chest) WITH off_hand=empty,
        //    and emit (bag OH + Chest) WITHOUT off_hand=empty.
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
        let tg_mage = generate_simc_input(&mage, SimType::TopGear, Some(&base), None).unwrap();
        assert_eq!(tg_mage.profileset_count, 3);
        assert!(
            tg_mage
                .simc_body
                .contains("profileset.\"bag_main_hand_0_Caster_Great_Staff\"+=off_hand=empty\n")
        );
        let stage = engine::simc_json::parse_stage(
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
        let pass2 = build_top_gear_combo_pass(
            &mage,
            &tg_mage.meta,
            &[(Tag::T1, stage)],
            4,
            12,
            Some(&base),
        )
        .expect("expected legal Pass 2 combos for Mage");
        assert_eq!(
            pass2.profileset_count, 2,
            "expected only (Staff+Chest) and (OH+Chest), got:\n{}",
            pass2.simc_body
        );
        assert!(
            !pass2.simc_body.contains("main_hand_off_hand"),
            "Pass 2 must never pair 2H main_hand with off_hand:\n{}",
            pass2.simc_body
        );
        assert!(
            pass2
                .simc_body
                .contains("profileset.\"combo_1_main_hand_chest\"+=main_hand=,id=700006,ilevel=334\n")
                && pass2
                    .simc_body
                    .contains("profileset.\"combo_1_main_hand_chest\"+=off_hand=empty\n"),
            "Pass 2 2H Staff+Chest combo must emit off_hand=empty:\n{}",
            pass2.simc_body
        );
        assert!(
            pass2
                .simc_body
                .contains("profileset.\"combo_2_off_hand_chest\"+=off_hand=,id=700007,ilevel=334\n")
                && !pass2
                    .simc_body
                    .contains("profileset.\"combo_2_off_hand_chest\"+=off_hand=empty\n"),
            "Pass 2 OH+Chest combo must keep equipped 1H Wand + bag OH:\n{}",
            pass2.simc_body
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn f1_missing_raidbots_metadata_fails_closed_for_2h_offhand_and_unique_weapons() {
        // 1. Mage with 1H+OH equipped and NO Raidbots metadata:
        //    - Named Staff bag swap ("Staff of the Lightning Serpent") MUST emit off_hand=empty!
        //    - Ambiguously named bag main_hand ("Vagabond's Torch") with no metadata MUST fail
        //      closed (skipped, never creating an illegal 2H+OH combo!).
        //    - Unverified bag off_hand ("Mystery Focus") with no metadata MUST fail closed!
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
        let tg = generate_simc_input(&mage_1h_oh, SimType::TopGear, None, None).unwrap();
        let staff_ps = &tg.meta[0].name;
        let chest_ps = &tg.meta[1].name;
        assert!(
            tg.simc_body.contains("+=main_hand=,id=159636,ilevel=334\n")
                && tg
                    .simc_body
                    .contains(&format!("profileset.\"{staff_ps}\"+=off_hand=empty\n")),
            "Mage Staff bag swap without Raidbots metadata must still emit off_hand=empty:\n{}",
            tg.simc_body
        );
        assert!(
            !tg.simc_body.contains("id=999123"),
            "Unverified bag main_hand without Raidbots metadata must fail closed when off_hand is equipped:\n{}",
            tg.simc_body
        );
        assert!(
            !tg.simc_body.contains("id=999124"),
            "Unverified bag off_hand without Raidbots metadata must fail closed:\n{}",
            tg.simc_body
        );
        assert!(tg.simc_body.contains("+=chest=,id=999125,ilevel=334\n"));

        // Pass 2 without Raidbots metadata: (Named Staff + Chest) must emit off_hand=empty!
        let stage = engine::simc_json::parse_stage(&format!(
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
        let pass2 = build_top_gear_combo_pass(&mage_1h_oh, &tg.meta, &[(Tag::T1, stage)], 4, 12, None)
            .expect("expected Staff + Chest Pass 2 combo");
        assert!(
            pass2
                .simc_body
                .contains("profileset.\"combo_1_main_hand_chest\"+=main_hand=,id=159636,ilevel=334\n")
                && pass2
                    .simc_body
                    .contains("profileset.\"combo_1_main_hand_chest\"+=off_hand=empty\n"),
            "Pass 2 Staff combo without Raidbots metadata must emit off_hand=empty:\n{}",
            pass2.simc_body
        );

        // 2. Non-Fury character with equipped main_hand and NO off_hand + missing metadata
        //    must treat main_hand as potentially 2H and block bag off_hand swaps.
        let mage_2h = parse_simc_text(
            "mage=\"StaffOnly\"\nlevel=90\nspec=frost\n\
             main_hand=,id=999200,ilevel=334\n\
             # Offhand Tome (334)\n\
             # off_hand=,id=999201,ilevel=334\n",
        )
        .unwrap();
        let tg_2h = generate_simc_input(&mage_2h, SimType::TopGear, None, None).unwrap();
        assert_eq!(tg_2h.profileset_count, 0);

        // 3. Missing uniqueEquipped metadata: fail closed on identical weapon ID across hands
        //    when swapping a weapon hand, while still allowing unrelated armor swaps on a
        //    baseline that already wears identical non-unique weapons.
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
        let tg_fury = generate_simc_input(&fury_no_meta, SimType::TopGear, None, None).unwrap();
        assert!(
            !tg_fury.simc_body.contains("+=off_hand=,id=268213"),
            "Missing uniqueEquipped metadata must fail closed on duplicate weapon IDs:\n{}",
            tg_fury.simc_body
        );
        assert!(tg_fury.simc_body.contains("+=back=,id=999300,ilevel=334\n"));

        let rogue_same_baseline = parse_simc_text(
            "rogue=\"Nemreaper\"\nlevel=90\nspec=subtlety\n\
             main_hand=,id=271099,ilevel=328\n\
             off_hand=,id=271099,ilevel=328\n\
             # Cloak Upgrade (334)\n\
             # back=,id=999301,ilevel=334\n",
        )
        .unwrap();
        let tg_rogue =
            generate_simc_input(&rogue_same_baseline, SimType::TopGear, None, None).unwrap();
        assert!(
            tg_rogue.simc_body.contains("+=back=,id=999301,ilevel=334\n"),
            "Unrelated armor swap must still work when baseline already shares weapon IDs:\n{}",
            tg_rogue.simc_body
        );
    }

    #[test]
    fn sim2_demon_hunter_redirects_dungeon_slice_to_dungeon_route() {
        // normalize_stages_for_class remaps DH Tag::Slice -> Tag::Route and deduplicates.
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
        let dh_ds = build_stage_args(inp, Tag::Slice, Some(rf), out, SimType::QuickSim, "demonhunter");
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
    fn sim3_spec_support_guard_blocks_all_7_healers_and_advises_aug_and_tanks() {
        let healers = [
            ("paladin", "holy"),
            ("priest", "discipline"),
            ("priest", "holy"),
            ("shaman", "restoration"),
            ("monk", "mistweaver"),
            ("evoker", "preservation"),
            ("druid", "restoration"),
        ];
        for (cls, spec) in healers {
            let p = parse_simc_text(&format!(
                "{cls}=\"Healer\"\nlevel=90\nspec={spec}\nhead=,id=100,ilevel=330\n"
            ))
            .unwrap();
            match check_spec_sim_support(&p) {
                SpecSimSupport::UnsupportedHealer { message, .. } => {
                    assert!(
                        message.contains("Questionably Epic Live"),
                        "expected helpful healer guidance for {cls}/{spec}: {message}"
                    );
                    assert!(
                        !message.contains("http") && !message.contains(".com"),
                        "healer guard message must not embed URLs or domains (D1): {message}"
                    );
                }
                other => panic!("expected UnsupportedHealer for {cls}/{spec}, got {other:?}"),
            }
        }

        let aug = parse_simc_text(
            "evoker=\"Augie\"\nlevel=90\nspec=augmentation\nhead=,id=100,ilevel=330\n",
        )
        .unwrap();
        assert!(matches!(
            check_spec_sim_support(&aug),
            SpecSimSupport::Advisory { .. }
        ));

        for (cls, spec) in [
            ("deathknight", "blood"),
            ("demonhunter", "vengeance"),
            ("druid", "guardian"),
            ("monk", "brewmaster"),
            ("paladin", "protection"),
            ("warrior", "protection"),
        ] {
            let tank = parse_simc_text(&format!(
                "{cls}=\"Tank\"\nlevel=90\nspec={spec}\nhead=,id=100,ilevel=330\n"
            ))
            .unwrap();
            assert!(
                matches!(
                    check_spec_sim_support(&tank),
                    SpecSimSupport::Advisory { .. }
                ),
                "expected DPS-only tank advisory for {cls}/{spec}"
            );
        }

        let dps = parse_simc_text(
            "demonhunter=\"Void\"\nlevel=90\nspec=devourer\nhead=,id=100,ilevel=330\n",
        )
        .unwrap();
        assert_eq!(check_spec_sim_support(&dps), SpecSimSupport::Supported);

        // Pre-flight guard inside run_local_sim rejects healers BEFORE trying to spawn simc_bin.
        let healer = parse_simc_text(
            "priest=\"Mercy\"\nlevel=90\nspec=holy\nhead=,id=100,ilevel=330\n",
        )
        .unwrap();
        let (tx, rx) = channel();
        let state = Arc::new(Mutex::new(RunnerChildState::default()));
        let ctx = eframe::egui::Context::default();
        run_local_sim(
            SimRequest {
                simc_bin: PathBuf::from("nonexistent_simc_binary_should_not_run"),
                root: std::env::temp_dir(),
                parsed: healer,
                sim_type: SimType::QuickSim,
                drop_ilvl: None,
                stages: vec![Tag::T1],
            },
            &state,
            &tx,
            &ctx,
        );
        match rx.try_recv().expect("expected pre-flight failure message") {
            SimMsg::Failed { message, details } => {
                assert!(message.contains("Holy Priest"));
                assert!(message.contains("Questionably Epic Live"));
                assert!(!message.contains("http") && !message.contains(".com"));
                assert!(details.contains("Pre-flight spec guard"));
            }
            other => panic!("expected SimMsg::Failed, got {other:?}"),
        }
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
        assert!(!parsed.equipped_items[1].has_active_embellishment());
        assert!(!parsed.bag_items[1].item.has_active_embellishment());

        // Pass 1: 1 active embellishment equipped (head) + 1 embellishment=none (wrist) ->
        // bag back with a 2nd real embellishment MUST be allowed!
        let tg = generate_simc_input(&parsed, SimType::TopGear, None, None).unwrap();
        assert_eq!(tg.profileset_count, 2);
        assert!(tg.simc_body.contains("+=back=,id=805010,ilevel=334,embellishment=darkmoon_sigil_hunt\n"));
        assert!(tg.simc_body.contains("+=waist=,id=805011,ilevel=334,embellishment=none\n"));

        // Pass 2: combining back (2nd active emb) + waist (embellishment=none) stays at 2 active
        // embellishments and MUST be allowed!
        let back_ps = &tg.meta[0].name;
        let waist_ps = &tg.meta[1].name;
        let stage = engine::simc_json::parse_stage(&format!(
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
        let pass2 = build_top_gear_combo_pass(&parsed, &tg.meta, &[(Tag::T1, stage)], 4, 12, None)
            .expect("expected Pass 2 combo when embellishment=none is ignored");
        assert_eq!(pass2.profileset_count, 1);
        assert!(pass2.simc_body.contains("+=back=,id=805010"));
        assert!(pass2.simc_body.contains("+=waist=,id=805011"));
    }

    #[test]
    fn sim4_preserves_embellishment_and_enforces_max_two_cap_in_top_gear() {
        // 1. Round-trip allowlisted embellishment= and drop invalid/smuggled tokens.
        let valid = parse_validated_item_line(
            "wrist=,id=251100,bonus_id=12854,embellishment=arcanoweave_lining,ilevel=334",
        )
        .unwrap();
        assert_eq!(valid.embellishment.as_deref(), Some("arcanoweave_lining"));
        assert!(valid.to_simc_line().contains(",embellishment=arcanoweave_lining"));
        assert_eq!(
            valid.to_item_spec().embellishment.as_deref(),
            Some("arcanoweave_lining")
        );

        let bad_emb = parse_validated_item_line(
            "wrist=,id=251100,embellishment=UPPER_BAD!$,ilevel=334",
        )
        .unwrap();
        assert_eq!(bad_emb.embellishment, None);

        // 2. Top Gear Pass 1: 2 embellishments equipped -> 3rd embellished bag slot blocked,
        //    same-slot replacement of an equipped embellished slot still allowed!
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
        assert!(parsed.render_simc().contains(",embellishment=arcanoweave_lining"));
        let tg = generate_simc_input(&parsed, SimType::TopGear, None, None).unwrap();
        assert!(
            !tg.simc_body.contains("id=800004"),
            "Pass 1 must block 3rd embellishment on back:\n{}",
            tg.simc_body
        );
        assert!(
            tg.simc_body
                .contains("+=head=,id=800005,ilevel=341,embellishment=prismatic_focusing_iris\n"),
            "Pass 1 must allow replacing existing embellished head:\n{}",
            tg.simc_body
        );

        // 3. Top Gear Pass 2: 1 embellishment equipped + 2 embellished bag winners + 1 plain winner
        //    -> reject 3-embellishment combo, accept both 2-embellishment combos!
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
        let p1 = generate_simc_input(&p2_parsed, SimType::TopGear, None, None).unwrap();
        assert_eq!(p1.profileset_count, 3);
        let stage = engine::simc_json::parse_stage(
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
        let pass2 = build_top_gear_combo_pass(&p2_parsed, &p1.meta, &[(Tag::T1, stage)], 4, 12, None)
            .expect("expected legal 2-embellishment combos");
        assert_eq!(pass2.profileset_count, 2);
        assert!(
            !pass2.simc_body.contains("back_waist"),
            "Pass 2 must reject combining 2 embellished bag items when 1 is already equipped:\n{}",
            pass2.simc_body
        );
        assert!(pass2.simc_body.contains("combo_1_back_feet"));
        assert!(pass2.simc_body.contains("combo_2_waist_feet"));
    }

    #[test]
    fn sim5_blocks_unique_equipped_weapons_across_hands_and_allows_non_unique_dw() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_sim5_unique_weapons_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(
            base.join("rb_instances.json"),
            r#"[{"id":2001,"name":"Test Raid","type":"raid","encounters":[{"id":3001,"name":"Boss"}]}]"#,
        )
        .unwrap();
        fs::write(
            base.join("rb_equippable-items.json"),
            r#"[
                {"id":268213,"name":"Maze-roa, Warlord's Fury","itemClass":2,"itemSubClass":1,"inventoryType":17,"uniqueEquipped":true,"stats":[{"id":4}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":268299,"name":"Plain 2H Greatsword","itemClass":2,"itemSubClass":8,"inventoryType":17,"uniqueEquipped":false,"stats":[{"id":4}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":271093,"name":"Zatha'tek, Breath of Corruption","itemClass":2,"itemSubClass":15,"inventoryType":13,"uniqueEquipped":true,"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":271099,"name":"Plain Dagger","itemClass":2,"itemSubClass":15,"inventoryType":13,"uniqueEquipped":false,"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]}
            ]"#,
        )
        .unwrap();

        // 1. Fury Warrior with unique 268213 in main_hand: Droptimizer blocks 268213 in off_hand
        //    (still allows upgrading 268213 in main_hand), and allows non-unique 268299 in both.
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
        let dr_fury = generate_simc_input(&fury, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        assert!(dr_fury.simc_body.contains("+=main_hand=,id=268213,ilevel=334"));
        assert!(
            !dr_fury.simc_body.contains("+=off_hand=,id=268213"),
            "Droptimizer must not dual-equip unique 268213:\n{}",
            dr_fury.simc_body
        );
        assert!(dr_fury.simc_body.contains("+=main_hand=,id=268299,ilevel=334"));
        assert!(dr_fury.simc_body.contains("+=off_hand=,id=268299,ilevel=334"));

        // Top Gear Pass 1: blocks unique 268213 in off_hand, allows non-unique 268299 in main_hand (even with 268299 in off_hand).
        let tg_fury = generate_simc_input(&fury, SimType::TopGear, Some(&base), None).unwrap();
        assert!(!tg_fury.simc_body.contains("+=off_hand=,id=268213"));
        assert!(tg_fury.simc_body.contains("+=main_hand=,id=268299,ilevel=334"));

        // 2. Subtlety Rogue with unique 271093 in main_hand: blocks 271093 in off_hand, allows non-unique 271099 in both.
        let sub = parse_simc_text(
            "rogue=\"Nemreaper\"\nlevel=90\nspec=subtlety\n\
             main_hand=,id=271093,ilevel=328\n\
             off_hand=,id=271099,ilevel=328\n",
        )
        .unwrap();
        let dr_sub = generate_simc_input(&sub, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        assert!(dr_sub.simc_body.contains("+=main_hand=,id=271093,ilevel=334"));
        assert!(!dr_sub.simc_body.contains("+=off_hand=,id=271093"));
        assert!(dr_sub.simc_body.contains("+=main_hand=,id=271099,ilevel=334"));
        assert!(dr_sub.simc_body.contains("+=off_hand=,id=271099,ilevel=334"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn sim6_sim7_sim8_sim9_sim10_weapon_cosmetic_nonseasonal_and_outlaw_filters() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_sim6_to_10_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(
            base.join("rb_instances.json"),
            r#"[{"id":2001,"name":"Test Raid","type":"raid","encounters":[{"id":3001,"name":"Boss"}]}]"#,
        )
        .unwrap();
        fs::write(
            base.join("rb_equippable-items.json"),
            r#"[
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

        // SIM6: Survival Hunter gets 2H Axe/Sword and DW 1H Axe/Sword/Dagger; excludes Fist/1H Mace/Bow.
        let surv = parse_simc_text(
            "hunter=\"Rexxar\"\nlevel=90\nspec=survival\nmain_hand=,id=810002,ilevel=320\noff_hand=,id=810003,ilevel=320\n",
        )
        .unwrap();
        let dr_surv = generate_simc_input(&surv, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        for want in ["id=268213", "id=810001", "id=810002", "id=810003", "id=810004"] {
            assert!(
                dr_surv.simc_body.contains(want),
                "Survival Hunter missing {want}:\n{}",
                dr_surv.simc_body
            );
        }
        assert!(dr_surv.simc_body.contains("+=off_hand=,id=810004,ilevel=334"));
        for banned in ["id=810005", "id=810006", "id=810007"] {
            assert!(
                !dr_surv.simc_body.contains(banned),
                "Survival Hunter must exclude {banned}:\n{}",
                dr_surv.simc_body
            );
        }

        // SIM7 + SIM8 + SIM9: Devourer DH gets Int Dagger 271092, excludes cosmetic 258045,
        // excludes nonSeasonal 268282, and caps fixedLevels item 810008 to 298!
        let dev = parse_simc_text(
            "demonhunter=\"Devour\"\nlevel=90\nspec=devourer\nmain_hand=,id=10,ilevel=320\noff_hand=,id=11,ilevel=320\n",
        )
        .unwrap();
        let dr_dev = generate_simc_input(&dev, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        assert!(dr_dev.simc_body.contains("+=main_hand=,id=271092,ilevel=334"));
        assert!(dr_dev.simc_body.contains("+=off_hand=,id=271092,ilevel=334"));
        assert!(!dr_dev.simc_body.contains("id=258045"), "cosmetic 258045 must be excluded");
        assert!(!dr_dev.simc_body.contains("id=268282"), "nonSeasonal 268282 must be excluded");
        assert!(
            dr_dev.simc_body.contains("+=feet=,id=810008,ilevel=298"),
            "fixedLevels item must cap ilvl to 298:\n{}",
            dr_dev.simc_body
        );

        // SIM7 + SIM8: Havoc DH excludes Daggers and cosmetic 258045.
        let havoc = parse_simc_text(
            "demonhunter=\"Illidan\"\nlevel=90\nspec=havoc\nmain_hand=,id=10,ilevel=320\noff_hand=,id=11,ilevel=320\n",
        )
        .unwrap();
        let dr_hav = generate_simc_input(&havoc, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        assert!(!dr_hav.simc_body.contains("id=810004"), "Havoc must exclude Daggers");
        assert!(!dr_hav.simc_body.contains("id=258045"), "Havoc must exclude cosmetic 258045");

        // SIM10: Outlaw Rogue gets Daggers ONLY in off_hand, never main_hand.
        let outlaw = parse_simc_text(
            "rogue=\"Pirate\"\nlevel=90\nspec=outlaw\nmain_hand=,id=810003,ilevel=320\noff_hand=,id=810004,ilevel=320\n",
        )
        .unwrap();
        let dr_out = generate_simc_input(&outlaw, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        assert!(
            !dr_out.simc_body.contains("+=main_hand=,id=810004"),
            "Outlaw Rogue must not put Dagger in main_hand:\n{}",
            dr_out.simc_body
        );
        assert!(dr_out.simc_body.contains("+=off_hand=,id=810004,ilevel=334"));
        assert!(dr_out.simc_body.contains("+=main_hand=,id=810003,ilevel=334"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn sim11_blocks_item_limit_category_704_plume_trinkets_across_droptimizer_and_top_gear() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_sim11_plumes_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(
            base.join("rb_instances.json"),
            r#"[{"id":2001,"name":"Test Raid","type":"raid","encounters":[{"id":3001,"name":"Boss"}]}]"#,
        )
        .unwrap();
        fs::write(
            base.join("rb_equippable-items.json"),
            r#"[
                {"id":249806,"name":"Radiant Plume","itemClass":4,"itemSubClass":0,"inventoryType":12,"itemLimit":{"category":704,"quantity":1},"specs":[261],"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":260235,"name":"Umbral Plume","itemClass":4,"itemSubClass":0,"inventoryType":12,"itemLimit":{"category":704,"quantity":1},"specs":[261],"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]}
            ]"#,
        )
        .unwrap();

        // Character wears Radiant Plume (249806) in trinket1.
        // Droptimizer & Top Gear Pass 1 must allow Umbral Plume (260235) in trinket1 (replacing 249806),
        // and MUST block 260235 in trinket2!
        let rogue = parse_simc_text(
            "rogue=\"Nemreaper\"\nlevel=90\nspec=subtlety\n\
             trinket1=,id=249806,ilevel=328\n\
             trinket2=,id=900001,ilevel=320\n\
             # Umbral Plume (334)\n\
             # trinket1=,id=260235,ilevel=334\n",
        )
        .unwrap();
        let dr = generate_simc_input(&rogue, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        assert!(dr.simc_body.contains("+=trinket1=,id=260235,ilevel=334"));
        assert!(
            !dr.simc_body.contains("+=trinket2=,id=260235"),
            "Droptimizer must not co-equip category 704 Plumes:\n{}",
            dr.simc_body
        );

        let tg = generate_simc_input(&rogue, SimType::TopGear, Some(&base), None).unwrap();
        assert!(tg.simc_body.contains("+=trinket1=,id=260235,ilevel=334"));
        assert!(
            !tg.simc_body.contains("+=trinket2=,id=260235"),
            "Top Gear Pass 1 must not co-equip category 704 Plumes:\n{}",
            tg.simc_body
        );

        // Pass 2: neither plume equipped; both plumes + back win Pass 1 -> Pass 2 must reject (trinket1=249806 + trinket2=260235).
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
        let tg2 = generate_simc_input(&rogue2, SimType::TopGear, Some(&base), None).unwrap();
        let stage = engine::simc_json::parse_stage(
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
        let pass2 = build_top_gear_combo_pass(
            &rogue2,
            &tg2.meta,
            &[(Tag::T1, stage)],
            4,
            12,
            Some(&base),
        )
        .expect("expected legal combos without dual Plumes");
        assert_eq!(pass2.profileset_count, 2);
        assert!(
            !pass2.simc_body.contains("trinket1_trinket2"),
            "Pass 2 must not combine category 704 Plumes:\n{}",
            pass2.simc_body
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn sim12_scopes_droptimizer_to_latest_season_raids_and_delves() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_sim12_season_scope_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(
            base.join("rb_instances.json"),
            r#"[
                {"id":-91,"name":"Season 1 Raids","type":"raid","encounters":[{"id":2733,"name":"S1 Boss"}]},
                {"id":-102,"name":"Season 2 Raids","type":"raid","encounters":[{"id":2888,"name":"S2 Boss"}]},
                {"id":1307,"name":"The Voidspire","type":"raid","encounters":[{"id":2733,"name":"S1 Boss"}]},
                {"id":1312,"name":"World Bosses","type":"raid","encounters":[{"id":2827,"name":"World Boss"}]},
                {"id":1320,"name":"The Venomous Abyss","type":"raid","encounters":[{"id":2888,"name":"S2 Boss"}]},
                {"id":-92,"name":"Delves Season 1","type":"delve-mid1","encounters":[{"id":-92,"name":"Delves Season 1"}]},
                {"id":-98,"name":"Delves Season 2","type":"delve-mid2","encounters":[{"id":-98,"name":"Delves Season 2"}]}
            ]"#,
        )
        .unwrap();
        fs::write(
            base.join("rb_equippable-items.json"),
            r#"[
                {"id":820001,"name":"S1 Raid Ring","itemClass":4,"itemSubClass":0,"inventoryType":11,"stats":[{"id":32}],"sources":[{"instanceId":1307,"encounterId":2733}]},
                {"id":820002,"name":"World Boss Ring","itemClass":4,"itemSubClass":0,"inventoryType":11,"stats":[{"id":32}],"sources":[{"instanceId":1312,"encounterId":2827}]},
                {"id":820003,"name":"S2 Raid Ring","itemClass":4,"itemSubClass":0,"inventoryType":11,"stats":[{"id":32}],"sources":[{"instanceId":1320,"encounterId":2888}]},
                {"id":820004,"name":"S1 Delve Ring","itemClass":4,"itemSubClass":0,"inventoryType":11,"stats":[{"id":32}],"sources":[{"instanceId":-92,"encounterId":-92}]},
                {"id":820005,"name":"S2 Delve Ring","itemClass":4,"itemSubClass":0,"inventoryType":11,"stats":[{"id":32}],"sources":[{"instanceId":-98,"encounterId":-98}]}
            ]"#,
        )
        .unwrap();

        let rogue = parse_simc_text(
            "rogue=\"Nemreaper\"\nlevel=90\nspec=subtlety\nhead=,id=10,ilevel=330\n",
        )
        .unwrap();
        let dr = generate_simc_input(&rogue, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        assert!(dr.simc_body.contains("id=820003"), "S2 raid drop must be included");
        assert!(dr.simc_body.contains("id=820005"), "S2 delve drop must be included");
        assert!(!dr.simc_body.contains("id=820001"), "S1 raid drop must be excluded");
        assert!(!dr.simc_body.contains("id=820002"), "World Boss drop must be excluded");
        assert!(!dr.simc_body.contains("id=820004"), "S1 delve drop must be excluded");

        let _ = fs::remove_dir_all(&base);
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
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_sim13_gems_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(
            base.join("rb_instances.json"),
            r#"[{"id":2001,"name":"Test Raid","type":"raid","encounters":[{"id":3001,"name":"Boss"}]}]"#,
        )
        .unwrap();
        fs::write(
            base.join("rb_equippable-items.json"),
            r#"[
                {"id":310001,"name":"Drop Helm","itemClass":4,"itemSubClass":2,"inventoryType":1,"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":310002,"name":"Drop Wrist","itemClass":4,"itemSubClass":2,"inventoryType":9,"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":310003,"name":"Drop Belt","itemClass":4,"itemSubClass":2,"inventoryType":6,"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]},
                {"id":268265,"name":"Aqirbane Reliquary","itemClass":4,"itemSubClass":0,"inventoryType":2,"hasSockets":true,"socketInfo":{"sockets":[{"type":"PRISMATIC"}]},"stats":[{"id":32}],"sources":[{"instanceId":2001,"encounterId":3001}]}
            ]"#,
        )
        .unwrap();

        let dr = generate_simc_input(&parsed, SimType::Droptimizer, Some(&base), Some(334)).unwrap();
        assert!(
            dr.simc_body.contains("+=head=,id=310001,ilevel=334,gem_id=240983\n"),
            "socketed head must carry gem_id:\n{}",
            dr.simc_body
        );
        assert!(
            dr.simc_body.contains("+=wrist=,id=310002,ilevel=334,gem_id=240983\n"),
            "socketed wrist must carry gem_id:\n{}",
            dr.simc_body
        );
        assert!(
            dr.simc_body.contains("+=waist=,id=310003,ilevel=334,gems=150crit\n"),
            "socketed waist with gems= fallback must carry gems:\n{}",
            dr.simc_body
        );
        assert!(
            dr.simc_body
                .contains("+=neck=,id=268265,ilevel=334,gem_id=240983/240984\n"),
            "same-item upgrade of 2-gem 268265 must preserve both gems:\n{}",
            dr.simc_body
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn sim18_build_top_gear_combo_pass_bounds_large_max_slots_without_exponential_blowup() {
        let slots = [
            "head", "neck", "shoulder", "back", "chest", "wrist", "hands", "waist", "legs",
            "feet", "finger1", "trinket1",
        ];
        let mut prof = String::from("rogue=\"Nemreaper\"\nlevel=90\nspec=subtlety\n");
        for (i, s) in slots.iter().enumerate() {
            prof.push_str(&format!("{s}=,id={},ilevel=320\n", 1000 + i));
        }
        for (i, s) in slots.iter().enumerate() {
            prof.push_str(&format!("# BagItem{i} (334)\n# {s}=,id={},ilevel=334\n", 2000 + i));
        }
        let parsed = parse_simc_text(&prof).unwrap();
        let pass1 = generate_simc_input(&parsed, SimType::TopGear, None, None).unwrap();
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
        let stage = engine::simc_json::parse_stage(&json).unwrap();
        let pass2 = build_top_gear_combo_pass(&parsed, &pass1.meta, &[(Tag::T1, stage)], 20, 10, None)
            .expect("expected bounded Pass 2 output");
        assert_eq!(pass2.profileset_count, 10);
    }

    #[test]
    fn b1_parse_simc_unusual_inputs_bom_crlf_unicode_and_truncated_lines() {
        let with_bom = "\u{FEFF}rogue=\"José\"\r\nlevel=90\r\nspec=subtlety\r\n# Broken item\r\nhead=,id=notanumber\r\nneck=,id=251142,ilevel=341\r\n";
        let parsed = parse_simc_text(with_bom).unwrap();
        assert_eq!(parsed.character_name, "José");
        assert_eq!(parsed.equipped_count, 1);
        assert_eq!(parsed.equipped_items[0].slot, "neck");
        assert!(parsed.char_slug().is_ok());

        // Truncated class header or missing both spec and gear rejected.
        assert!(parse_simc_text("rogue=\"\"").is_err());
        assert!(parse_simc_text("rogue=\"Lonely\"\nlevel=90\n").is_err());
    }

    #[test]
    fn b1_stage_args_use_explicit_input_option_for_paths_with_spaces_unicode_and_equals() {
        let input = Path::new(r"C:\Users\José A=B\My Sims\run_1.simc");
        let route = Path::new(r"C:\Users\José A=B\My Sims\route=m+.simc");
        let out = Path::new(r"C:\Users\José A=B\My Sims\out_rt.json");
        let args = build_stage_args(input, Tag::Route, Some(route), out, SimType::QuickSim, "rogue");
        assert_eq!(
            args[0],
            format!("input={}", input.to_string_lossy()),
            "input path containing '=' must use explicit input=<path> option, got: {:?}",
            args[0]
        );
        assert!(
            args.iter().any(|a| a == &format!("input={}", route.to_string_lossy())),
            "route path containing '=' must use explicit input=<path> option, got: {args:?}"
        );
        assert!(args.iter().any(|a| a == &format!("json2={}", out.to_string_lossy())));
    }

    #[test]
    fn b1_run_local_sim_fails_cleanly_on_missing_bin_nonzero_exit_empty_json_and_truncated_json() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_b1_sim_runner_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("root");
        let bins = base.join("bins");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&bins).unwrap();

        let parsed = parse_simc_text(SAMPLE_ROGUE).unwrap();
        let ctx = eframe::egui::Context::default();

        let run_and_wait = |simc_bin: PathBuf| -> SimMsg {
            let req = SimRequest {
                simc_bin,
                root: root.clone(),
                parsed: parsed.clone(),
                sim_type: SimType::QuickSim,
                drop_ilvl: None,
                stages: vec![Tag::T1],
            };
            let handle = start_local_sim(req, ctx.clone());
            loop {
                match handle.rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap() {
                    SimMsg::Progress { .. } => continue,
                    terminal => return terminal,
                }
            }
        };

        // 1. Missing binary fails cleanly.
        assert!(matches!(
            run_and_wait(bins.join("missing_simc.exe")),
            SimMsg::Failed { .. }
        ));

        #[cfg(windows)]
        {
            // 2. Non-zero exit code fails cleanly.
            let nz = bins.join("nonzero.cmd");
            fs::write(&nz, "@echo off\r\necho boom 1>&2\r\nexit /b 40\r\n").unwrap();
            assert!(matches!(run_and_wait(nz), SimMsg::Failed { .. }));

            // 3. Exit 0 writing an EMPTY 0-byte json2 file MUST fail and NOT publish!
            let empty_json = bins.join("empty_json.cmd");
            fs::write(
                &empty_json,
                "@echo off\r\nfor %%A in (%*) do (\r\n  set \"arg=%%~A\"\r\n  setlocal enabledelayedexpansion\r\n  if \"!arg:~0,6!\"==\"json2=\" (\r\n    type nul > \"!arg:~6!\"\r\n  )\r\n  endlocal\r\n)\r\nexit /b 0\r\n",
            )
            .unwrap();
            assert!(
                matches!(run_and_wait(empty_json), SimMsg::Failed { .. }),
                "empty 0-byte json2 output must emit SimMsg::Failed, not Completed"
            );

            // 4. Exit 0 writing TRUNCATED JSON MUST fail and NOT publish!
            let trunc_json = bins.join("trunc_json.cmd");
            fs::write(
                &trunc_json,
                "@echo off\r\nfor %%A in (%*) do (\r\n  set \"arg=%%~A\"\r\n  setlocal enabledelayedexpansion\r\n  if \"!arg:~0,6!\"==\"json2=\" (\r\n    echo {\"sim\":{\"players\":[ > \"!arg:~6!\"\r\n  )\r\n  endlocal\r\n)\r\nexit /b 0\r\n",
            )
            .unwrap();
            assert!(
                matches!(run_and_wait(trunc_json), SimMsg::Failed { .. }),
                "truncated json2 output must emit SimMsg::Failed, not Completed"
            );
        }

        // Zero runs should have been published to sims/out/ from any failed sim.
        assert!(engine::runs::discover(&root).is_empty());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn b1_bounded_log_ring_caps_memory_and_repeated_runs_produce_unique_ids() {
        let mut ring = VecDeque::new();
        for i in 0..1000 {
            push_bounded_log_line(&mut ring, format!("line-{i}-{}", "x".repeat(5000)));
        }
        assert_eq!(ring.len(), MAX_STAGE_LOG_LINES);
        assert!(ring.front().unwrap().starts_with("line-744-"));
        assert!(ring.back().unwrap().starts_with("line-999-"));
        assert!(ring.iter().all(|l| l.len() <= MAX_STAGE_LOG_LINE_BYTES + 4));

        // Repeated local run IDs in a tight loop are strictly unique.
        let mut ids = HashSet::new();
        for _ in 0..50 {
            assert!(ids.insert(generate_run_id(SimType::TopGear)));
        }
    }

    #[test]
    fn f4b_run_single_stage_cancel_does_not_block_on_grandchild_open_pipe() {
        let (simc_bin, args): (&Path, Vec<String>) = if cfg!(windows) {
            // Grandchild `ping` inherits stdout/stderr handles and keeps them open for ~5s
            // even after `cmd.exe` is killed on Cancel.
            (
                Path::new("cmd"),
                vec![
                    "/C".into(),
                    "start /B ping -n 6 127.0.0.1 & ping -n 6 127.0.0.1".into(),
                ],
            )
        } else {
            (Path::new("sh"), vec!["-c".into(), "sleep 5 & sleep 5".into()])
        };

        let state = Arc::new(Mutex::new(RunnerChildState::default()));
        let cancel_state = state.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(250));
            cancel_and_reap(&cancel_state);
        });

        let (tx, _rx) = channel();
        let ctx = eframe::egui::Context::default();
        let mut log_lines = Vec::new();
        let t0 = Instant::now();
        let outcome = run_single_stage(
            simc_bin,
            &args,
            1,
            1,
            "1 Target",
            t0,
            &state,
            &mut log_lines,
            &tx,
            &ctx,
        );
        let elapsed = t0.elapsed();
        assert!(
            matches!(outcome, StageRunOutcome::Cancelled),
            "expected Cancelled outcome"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "cancelled run_single_stage blocked on inherited pipe handles for {elapsed:?}"
        );
    }

    #[test]
    fn f4c_top_gear_pass2_merge_failure_leaves_pass1_stage1_unmodified() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_f4c_pass2_merge_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let pass1_t1_json = r#"{"version":"1210-01","sim":{"options":{"fight_style":"Patchwerk","desired_targets":1},"players":[{"name":"Nem","specialization":"Subtlety Rogue","collected_data":{"dps":{"mean":100000.0,"mean_std_dev":50.0}}}],"profilesets":{"results":[{"name":"bag_head_0","mean":101000.0,"mean_std_dev":50.0}]}}}"#;
        let pass1_t5_json = r#"{"version":"1210-01","sim":{"options":{"fight_style":"Patchwerk","desired_targets":5},"players":[{"name":"Nem","specialization":"Subtlety Rogue","collected_data":{"dps":{"mean":300000.0,"mean_std_dev":80.0}}}],"profilesets":{"results":[{"name":"bag_head_0","mean":303000.0,"mean_std_dev":80.0}]}}}"#;
        let combo_t1_json = r#"{"version":"1210-01","sim":{"profilesets":{"results":[{"name":"combo_1_head_chest","mean":104000.0,"mean_std_dev":50.0}]}}}"#;
        let corrupt_combo_t5 = "{ truncated pass2 json";

        let p1_t1 = base.join("run_1t.json");
        let p1_t5 = base.join("run_5t.json");
        let c2_t1 = base.join("run_combo_1t.json");
        let c2_t5 = base.join("run_combo_5t.json");
        fs::write(&p1_t1, pass1_t1_json).unwrap();
        fs::write(&p1_t5, pass1_t5_json).unwrap();
        fs::write(&c2_t1, combo_t1_json).unwrap();
        fs::write(&c2_t5, corrupt_combo_t5).unwrap();

        let mut staged = BTreeMap::new();
        staged.insert(Tag::T1, p1_t1.clone());
        staged.insert(Tag::T5, p1_t5.clone());
        let mut combos = BTreeMap::new();
        combos.insert(Tag::T1, c2_t1.clone());
        combos.insert(Tag::T5, c2_t5.clone());

        // Stage 1 merges cleanly, stage 2 fails -> merge must abort and leave Stage 1 Pass 1 file UNMODIFIED.
        let ok = merge_pass2_staged_outputs(&base, "run", &mut staged, &combos);
        assert!(!ok, "corrupt stage 2 combo JSON must fail merge");
        assert_eq!(staged.get(&Tag::T1), Some(&p1_t1));
        assert_eq!(
            fs::read_to_string(&p1_t1).unwrap(),
            pass1_t1_json,
            "Pass 1 stage 1 file must remain byte-for-byte unmodified when stage 2 fails"
        );
        assert_eq!(fs::read_to_string(&p1_t5).unwrap(), pass1_t5_json);

        // When both stages are valid, merge succeeds and swaps staged_outputs to merged files.
        let combo_t5_json = r#"{"version":"1210-01","sim":{"profilesets":{"results":[{"name":"combo_1_head_chest","mean":310000.0,"mean_std_dev":80.0}]}}}"#;
        fs::write(&c2_t5, combo_t5_json).unwrap();
        let ok2 = merge_pass2_staged_outputs(&base, "run", &mut staged, &combos);
        assert!(ok2);
        let merged_t1 = fs::read_to_string(staged.get(&Tag::T1).unwrap()).unwrap();
        assert!(merged_t1.contains("combo_1_head_chest"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn p1_1_cancel_commit_guard_merge_cancel_rollback_and_join_if_committing() {
        use std::sync::atomic::AtomicBool;

        // 1. Cancelled state blocks try_begin_commit cleanly.
        let state = Mutex::new(RunnerChildState::default());
        cancel_and_reap(&state);
        assert!(try_begin_commit(&state).is_none());

        // 2. Active try_begin_commit sets `committing = true` and clears on Drop.
        let state2 = Mutex::new(RunnerChildState::default());
        {
            let _guard = try_begin_commit(&state2).expect("commit allowed when not cancelled");
            assert!(state2.lock().unwrap().committing);
        }
        assert!(!state2.lock().unwrap().committing);

        // 3. Cancel between Pass 2 merge stages returns Cancelled and leaves Pass 1 untouched.
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_p1_1_cancel_rollback_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let sims_dir = base.join("sims");
        let out_dir = sims_dir.join("out");
        let stage_dir = sims_dir.join(".run-stage-test");
        fs::create_dir_all(&out_dir).unwrap();
        fs::create_dir_all(&stage_dir).unwrap();

        let p1_json = r#"{"version":"1210-01","sim":{"options":{"fight_style":"Patchwerk","desired_targets":1},"players":[{"name":"Nem","specialization":"Subtlety Rogue","collected_data":{"dps":{"mean":100000.0,"mean_std_dev":50.0}}}],"profilesets":{"results":[{"name":"bag_head_0","mean":101000.0,"mean_std_dev":50.0}]}}}"#;
        let c2_json = r#"{"version":"1210-01","sim":{"profilesets":{"results":[{"name":"combo_1","mean":104000.0,"mean_std_dev":50.0}]}}}"#;
        let p1_t1 = stage_dir.join("run_1t.json");
        let p1_t5 = stage_dir.join("run_5t.json");
        let c2_t1 = stage_dir.join("run_combo_1t.json");
        let c2_t5 = stage_dir.join("run_combo_5t.json");
        fs::write(&p1_t1, p1_json).unwrap();
        fs::write(&p1_t5, p1_json).unwrap();
        fs::write(&c2_t1, c2_json).unwrap();
        fs::write(&c2_t5, c2_json).unwrap();

        let mut staged = BTreeMap::new();
        staged.insert(Tag::T1, p1_t1.clone());
        staged.insert(Tag::T5, p1_t5.clone());
        let mut combos = BTreeMap::new();
        combos.insert(Tag::T1, c2_t1);
        combos.insert(Tag::T5, c2_t5);

        let calls = std::sync::atomic::AtomicUsize::new(0);
        let res = merge_pass2_staged_outputs_cancellable(
            &stage_dir,
            "run",
            &mut staged,
            &combos,
            || calls.fetch_add(1, Ordering::Relaxed) >= 2,
        );
        assert_eq!(res, Pass2MergeResult::Cancelled);
        assert_eq!(staged.get(&Tag::T1), Some(&p1_t1));

        // 4. publish_sim_run rolls back .simc, _meta.json, and already-published stage 1 on stage 2 failure.
        let mut pub_staged = BTreeMap::new();
        pub_staged.insert(Tag::T1, p1_t1.clone());
        pub_staged.insert(Tag::T5, stage_dir.join("missing_stage_5t.json"));
        let meta = vec![GeneratedMetaEntry {
            name: "bag_head_0".into(),
            slot: "head".into(),
            kind: "owned".into(),
            id: 100,
            item: "Helm".into(),
            source: "Owned".into(),
            boss: String::new(),
            owned: true,
            ilvl: Some(334),
        }];
        let err = publish_sim_run(&sims_dir, &out_dir, "rollback_run", "rogue=\"Nem\"\n", &meta, &pub_staged);
        assert!(err.is_err());
        assert!(!sims_dir.join("rollback_run.simc").exists());
        assert!(!sims_dir.join("rollback_run_meta.json").exists());
        assert!(!out_dir.join("rollback_run_1t.json").exists());
        assert!(!out_dir.join("rollback_run_5t.json").exists());

        // 5. SimJobHandle::drop does NOT delete worker staging dir, and join_if_committing waits for worker.
        let finished = Arc::new(AtomicBool::new(false));
        let finished_w = finished.clone();
        let st = Arc::new(Mutex::new(RunnerChildState {
            cancelled: false,
            committing: true,
            child: None,
            #[cfg(windows)]
            job: None,
        }));
        let st_w = st.clone();
        let (_tx, rx) = channel();
        let worker = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(60));
            finished_w.store(true, Ordering::Release);
            st_w.lock().unwrap().committing = false;
        });
        let mut handle = SimJobHandle::from_parts_for_test(rx, st, Some(worker));
        handle.cancel();
        handle.join_if_committing();
        assert!(finished.load(Ordering::Acquire), "join_if_committing must wait for committing worker");
        drop(handle);
        assert!(stage_dir.is_dir(), "SimJobHandle::drop must never race-delete worker staging dir");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn p1_8_sweep_stale_staging_dirs_cleans_dead_pids_and_keeps_live_pids() {
        let root = std::env::temp_dir().join(format!(
            "nem_sim_coach_p1_8_sweep_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let sims_dir = root.join("rogue").join("subtlety_nem").join("sims");
        fs::create_dir_all(&sims_dir).unwrap();

        // Spawn a short-lived process and wait for it so we have a guaranteed dead PID.
        let mut dead_child = if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.args(["/C", "exit 0"]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", "exit 0"]);
            c
        }
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
        let dead_pid = dead_child.id();
        let _ = dead_child.wait();
        assert!(!is_process_alive(dead_pid));
        assert!(is_process_alive(std::process::id()));

        let stale = sims_dir.join(format!(".run-stage-{dead_pid}-12345-1"));
        let active = sims_dir.join(format!(".run-stage-{}-12345-2", std::process::id()));
        let normal = sims_dir.join("out");
        fs::create_dir_all(&stale).unwrap();
        fs::create_dir_all(&active).unwrap();
        fs::create_dir_all(&normal).unwrap();

        let swept = sweep_stale_staging_dirs(&root);
        assert_eq!(swept, 1);
        assert!(!stale.exists(), "dead-PID staging folder must be swept");
        assert!(active.is_dir(), "live-PID staging folder must be preserved");
        assert!(normal.is_dir(), "non-staging folder must be preserved");

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn p1_8_windows_job_object_kills_assigned_child_on_close() {
        #[cfg(target_pointer_width = "64")]
        assert_eq!(
            std::mem::size_of::<win_job::JobObjectExtendedLimitInformation>(),
            144
        );
        #[cfg(target_pointer_width = "32")]
        assert_eq!(
            std::mem::size_of::<win_job::JobObjectExtendedLimitInformation>(),
            112
        );

        let job = win_job::WinJobObject::new_kill_on_close().expect("create Windows Job Object");
        let mut child = Command::new("cmd")
            .args(["/C", "ping -n 10 127.0.0.1 > nul"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleeper child");
        assert!(job.assign_child(&child), "assign child to Job Object");

        // Closing the Job Object handle must immediately terminate the child without child.kill().
        drop(job);
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        let mut exited = false;
        while Instant::now() < deadline {
            if child.try_wait().unwrap().is_some() {
                exited = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        if !exited {
            let _ = child.kill();
            let _ = child.wait();
        }
        assert!(exited, "Job Object close must terminate assigned child process");
    }

    #[test]
    fn p1_11_progressbar_arg_cr_splitting_and_incremental_raw_byte_cap() {
        let inp = Path::new("in.simc");
        let out = Path::new("out.json");
        let args = build_stage_args(inp, Tag::T1, None, out, SimType::TopGear, "rogue");
        assert!(
            args.iter().any(|a| a == "progressbar_type=1"),
            "build_stage_args must pass progressbar_type=1 for live log output"
        );

        // Split \r-terminated SimC progress lines cleanly and collapse \r\n without empty lines.
        let cr_stream: &[u8] = b"Simulating 10%\rSimulating 20%\rDone\r\nNext line\n";
        let mut lines = Vec::new();
        drain_lossy_lines(cr_stream, |l| lines.push(l));
        assert_eq!(lines, vec!["Simulating 10%", "Simulating 20%", "Done", "Next line"]);

        // Enforce MAX_STAGE_LOG_LINE_BYTES incrementally on huge single-line output.
        let mut huge = vec![b'X'; MAX_STAGE_LOG_LINE_BYTES + 200_000];
        huge.extend_from_slice(b"\nafter_huge");
        let mut capped = Vec::new();
        drain_lossy_lines(huge.as_slice(), |l| capped.push(l));
        assert_eq!(capped.len(), 2);
        assert!(capped[0].ends_with('…'));
        assert_eq!(
            capped[0].len(),
            MAX_STAGE_LOG_LINE_BYTES + '…'.len_utf8(),
            "oversized line must be capped at MAX_STAGE_LOG_LINE_BYTES + ellipsis"
        );
        assert_eq!(capped[1], "after_huge");
    }

    #[test]
    fn p1_12_failed_top_gear_pass2_emits_completed_with_structured_warning() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_p1_12_pass2_warn_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let simc_text = r#"
rogue="Pass2Test"
level=90
spec=subtlety
head=,id=100001,ilevel=330
chest=,id=100002,ilevel=330
### Gear from Bags
# Bag Helm (341)
# head=,id=200001,ilevel=341
# Bag Chest (341)
# chest=,id=200002,ilevel=341
"#;
        let parsed = parse_simc_text(simc_text).unwrap();

        // Fake simc wrapper: Pass 1 writes valid JSON2 with both bag items beating baseline;
        // Pass 2 (`_combos.simc`) logs an error and exits non-zero.
        #[cfg(windows)]
        let fake_simc = {
            let p = base.join("fake_simc.cmd");
            let script = r#"@echo off
setlocal enabledelayedexpansion
set "INPUT=%~1"
set "JSONOUT="
for %%A in (%*) do (
  set "ARG=%%~A"
  if "!ARG:~0,6!"=="json2=" set "JSONOUT=!ARG:~6!"
)
echo !INPUT! | findstr /I "_combos.simc" >nul
if not errorlevel 1 (
  echo SIMC_PASS2_BOOM_ERROR
  exit /b 42
)
> "!JSONOUT!" echo {"version":"1210-01","sim":{"options":{"fight_style":"Patchwerk","desired_targets":1},"players":[{"name":"Pass2Test","specialization":"Subtlety Rogue","collected_data":{"dps":{"mean":100000.0,"mean_std_dev":50.0}}}],"profilesets":{"results":[{"name":"bag_head_0_Bag_Helm","mean":105000.0,"mean_std_dev":50.0},{"name":"bag_chest_1_Bag_Chest","mean":104000.0,"mean_std_dev":50.0}]}}}
exit /b 0
"#;
            fs::write(&p, script).unwrap();
            p
        };
        #[cfg(not(windows))]
        let fake_simc = {
            use std::os::unix::fs::PermissionsExt;
            let p = base.join("fake_simc.sh");
            let script = r#"#!/bin/sh
INPUT="$1"
JSONOUT=""
for arg in "$@"; do
  case "$arg" in
    json2=*) JSONOUT="${arg#json2=}" ;;
  esac
done
case "$INPUT" in
  *_combos.simc)
    echo "SIMC_PASS2_BOOM_ERROR"
    exit 42
    ;;
esac
cat > "$JSONOUT" <<'EOF'
{"version":"1210-01","sim":{"options":{"fight_style":"Patchwerk","desired_targets":1},"players":[{"name":"Pass2Test","specialization":"Subtlety Rogue","collected_data":{"dps":{"mean":100000.0,"mean_std_dev":50.0}}}],"profilesets":{"results":[{"name":"bag_head_0_Bag_Helm","mean":105000.0,"mean_std_dev":50.0},{"name":"bag_chest_1_Bag_Chest","mean":104000.0,"mean_std_dev":50.0}]}}}
EOF
exit 0
"#;
            fs::write(&p, script).unwrap();
            let mut perms = fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&p, perms).unwrap();
            p
        };

        let (tx, rx) = channel();
        let state = Arc::new(Mutex::new(RunnerChildState::default()));
        let ctx = eframe::egui::Context::default();
        run_local_sim(
            SimRequest {
                simc_bin: fake_simc,
                root: base.clone(),
                parsed,
                sim_type: SimType::TopGear,
                drop_ilvl: None,
                stages: vec![Tag::T1],
            },
            &state,
            &tx,
            &ctx,
        );

        let mut completed = None;
        while let Ok(msg) = rx.try_recv() {
            if let SimMsg::Completed {
                char_key,
                run_id,
                player,
                warning,
            } = msg
            {
                completed = Some((char_key, run_id, player, warning));
            }
        }
        let (_, run_id, player, warning) =
            completed.expect("Pass 1 fallback must still emit SimMsg::Completed");
        assert_eq!(player, "Pass2Test");
        let warn = warning.expect("Failed Top Gear Pass 2 must attach a structured warning");
        assert!(warn.summary.contains("Pass 2"));
        assert!(
            warn.log_tail
                .iter()
                .any(|l| l.contains("SIMC_PASS2_BOOM_ERROR") || l.contains("exited")),
            "warning log_tail should include Pass 2 failure context: {:?}",
            warn.log_tail
        );
        // Pass 1 output was published cleanly.
        assert!(
            base.join("rogue")
                .join("subtlety_pass2test")
                .join("sims")
                .join("out")
                .join(format!("{run_id}_1t.json"))
                .is_file()
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn p2_3_item_meta_and_droptimizer_scanner_cache_arc_and_invalidate_on_change() {
        let dir = std::env::temp_dir().join(format!(
            "nem_sim_coach_p2_3_scanner_cache_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let items_path = dir.join("rb_equippable-items.json");
        fs::write(
            &items_path,
            r#"[
                {
                    "id": 910001,
                    "name": "Scanner Blade",
                    "itemClass": 2,
                    "itemSubClass": 15,
                    "inventoryType": 13,
                    "uniqueEquipped": true,
                    "itemLimit": {"category": 512, "quantity": 2},
                    "socketInfo": {"sockets": [{"type": "PRISMATIC"}]},
                    "fixedLevels": [{"itemLevel": 334}, {"itemLevel": 341}],
                    "stats": [{"id": 3, "alloc": 500}],
                    "sources": [{"instanceId": -1, "encounterId": 1030}],
                    "specs": [261],
                    "allowableClasses": [4],
                    "unusedHugeBlob": {"nested": [1, 2, 3, "skip me"]}
                }
            ]"#,
        )
        .unwrap();

        let meta1 = load_raidbots_item_meta_cached(&dir).unwrap();
        let meta2 = load_raidbots_item_meta_cached(&dir).unwrap();
        assert!(Arc::ptr_eq(&meta1, &meta2), "identical file stamp must reuse cached Arc");
        let entry = meta1.get(&910001).unwrap();
        assert_eq!(entry.inventory_type, 13);
        assert_eq!(entry.item_subclass, 15);
        assert!(entry.unique_equipped);
        assert_eq!(
            entry.item_limit,
            Some(ItemLimit {
                category: 512,
                quantity: 2
            })
        );

        let drop1 = load_droptimizer_items_cached(&dir).unwrap();
        let drop2 = load_droptimizer_items_cached(&dir).unwrap();
        assert!(Arc::ptr_eq(&drop1, &drop2), "droptimizer scanner must reuse cached Arc");
        assert_eq!(drop1.items.len(), 1);
        assert_eq!(drop1.items[0].socket_count, 1);
        assert_eq!(drop1.items[0].max_fixed_ilvl, Some(341));
        assert_eq!(drop1.items[0].stat_ids, vec![3]);
        assert_eq!(drop1.items[0].sources, vec![(-1, 1030)]);

        // Updating the file invalidates the stamp and returns a fresh Arc.
        fs::write(
            &items_path,
            r#"[{"id": 910001, "name": "Scanner Blade Updated", "inventoryType": 17, "itemSubClass": 8, "uniqueEquipped": false}]"#,
        )
        .unwrap();
        let meta3 = load_raidbots_item_meta_cached(&dir).unwrap();
        assert!(!Arc::ptr_eq(&meta1, &meta3));
        assert_eq!(meta3.get(&910001).unwrap().inventory_type, 17);
        assert!(!meta3.get(&910001).unwrap().unique_equipped);

        let _ = fs::remove_dir_all(&dir);
    }
}
