//! Zero-CLI `/simc` parser, profileset generator (Top Gear, Droptimizer, Quick Sim, Stat Weights),
//! and asynchronous local SimulationCraft runner with clean cancellation and zero-orphan Drop.
use crate::engine_mgr::{atomic_replace_file, copy, write_atomic_bytes};
use engine::simc_input::{self, ItemSpec};
use engine::simc_json::Tag;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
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
        out
    }

    pub fn to_simc_line(&self) -> String {
        format!("{}={}", self.slot, self.to_simc_value())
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
/// Rejects whitespace-smuggled trailing tokens, `$(...)` expansions, path characters, and
/// drops any non-allowlisted attribute keys.
pub fn parse_validated_item_line(line: &str) -> Option<ValidatedItem> {
    let trimmed = line.trim();
    if trimmed.is_empty()
        || has_forbidden_simc_chars(trimmed)
        || trimmed.chars().any(char::is_whitespace)
    {
        return None;
    }
    let (raw_slot, rest) = trimmed.split_once('=')?;
    let slot = simc_input::norm_slot(&raw_slot.to_ascii_lowercase());
    if !is_profile_slot(&slot) || rest.is_empty() {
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

    for (idx, part) in rest.split(',').enumerate() {
        if part.is_empty() {
            continue;
        }
        let Some((k, v)) = part.split_once('=') else {
            // Position 0 may be an optional item name token before the first comma; anything
            // else without `=` is ignored.
            if idx == 0 {
                continue;
            }
            continue;
        };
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

#[derive(Clone, Debug, Serialize)]
pub struct GeneratedMetaEntry {
    pub name: String,
    pub slot: String,
    pub kind: String,
    pub id: u32,
    pub item: String,
    pub source: String,
    pub boss: String,
    pub owned: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ilvl: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct GeneratedSimInput {
    pub simc_body: String,
    pub meta: Vec<GeneratedMetaEntry>,
    pub profileset_count: usize,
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

/// Builds the `.simc` input (regenerated strictly from validated `ParsedSimc` structs +
/// profilesets/scale factors) and optional `meta.json` entries.
pub fn generate_simc_input(
    parsed: &ParsedSimc,
    sim_type: SimType,
    raidbots_dir: Option<&Path>,
    drop_ilvl: Option<u32>,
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

    match sim_type {
        SimType::QuickSim => {}
        SimType::StatWeights => {
            body.push_str("# Nem Sim Coach — Stat Weights\n");
            body.push_str("calculate_scale_factors=1\n");
            body.push_str("scale_only=agility,strength,intellect,crit,haste,mastery,vers\n");
        }
        SimType::TopGear => {
            body.push_str("# Nem Sim Coach — Top Gear (Pass 1: single-slot bag swaps)\n");
            let mut seen_raw: HashSet<(String, String)> = HashSet::new();
            for (idx, bag) in parsed.bag_items.iter().enumerate() {
                if !simc_input::is_slot(&bag.item.slot) {
                    continue;
                }
                let clean_val = bag.item.to_simc_value();
                let slots_to_try: Vec<&str> = match bag.item.slot.as_str() {
                    "finger1" | "finger2" => vec!["finger1", "finger2"],
                    "trinket1" | "trinket2" => vec!["trinket1", "trinket2"],
                    s => vec![s],
                };
                for slot in slots_to_try {
                    if let Some(other) = paired_slot(slot)
                        && equipped_by_slot
                            .get(other)
                            .is_some_and(|eq| eq.id == bag.item.id)
                    {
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
                    "ranged" => (vec!["main_hand"], false),
                    s => (vec![s], false),
                };
                for slot in slots_to_try {
                    if !simc_input::is_slot(slot) {
                        continue;
                    }
                    if slot == "off_hand" && !allow_off_hand {
                        continue;
                    }
                    if let Some(other) = paired_slot(slot)
                        && equipped_by_slot
                            .get(other)
                            .is_some_and(|eq| eq.id == cand.id)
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
                    let mut item_val = format!(",id={},ilevel={target_ilvl}", cand.id);
                    if let Some(eq) = equipped_by_slot.get(slot) {
                        if let Some(eid) = eq.enchant_id {
                            item_val.push_str(&format!(",enchant_id={eid}"));
                        } else if let Some(ref enc) = eq.enchant {
                            item_val.push_str(&format!(",enchant={enc}"));
                        }
                        if cand.socket_count > 0 && !eq.gem_ids.is_empty() {
                            let n = eq.gem_ids.len().min(cand.socket_count);
                            item_val.push_str(",gem_id=");
                            item_val.push_str(&join_u32(&eq.gem_ids[..n]));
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
                        ilvl: Some(target_ilvl),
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
/// Pass 1 across distinct slots (preventing the same physical bag item from occupying both
/// paired slots simultaneously). Returns `None` if fewer than 2 distinct slots improved.
pub fn build_top_gear_combo_pass(
    parsed: &ParsedSimc,
    pass1_meta: &[GeneratedMetaEntry],
    pass1_stages: &[(Tag, engine::simc_json::Stage)],
    max_slots: usize,
    max_combos: usize,
) -> Option<GeneratedSimInput> {
    if pass1_stages.is_empty() || max_slots < 2 || max_combos == 0 {
        return None;
    }

    // Parse bag index from `bag_<slot>_<idx>_...` to ensure one physical bag item (or item id)
    // isn't duplicated across finger1+finger2 or trinket1+trinket2 in the same combo.
    struct Winner {
        slot: String,
        bag_idx: usize,
        item_id: u32,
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
        candidates.push(Winner {
            slot: m.slot.clone(),
            bag_idx,
            item_id: bag.item.id,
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

    let equipped_ids: HashMap<&str, u32> = parsed
        .equipped_items
        .iter()
        .map(|it| (it.slot.as_str(), it.id))
        .collect();
    let combo_has_paired_duplicate = |combo: &[usize]| -> bool {
        let mut final_ids = equipped_ids.clone();
        for &i in combo {
            final_ids.insert(winners[i].slot.as_str(), winners[i].item_id);
        }
        let ring_dup = final_ids
            .get("finger1")
            .zip(final_ids.get("finger2"))
            .is_some_and(|(a, b)| a == b);
        let trinket_dup = final_ids
            .get("trinket1")
            .zip(final_ids.get("trinket2"))
            .is_some_and(|(a, b)| a == b);
        ring_dup || trinket_dup
    };

    // Build combinations of sizes 2..=winners.len(), prioritizing the full combination of all
    // winners first, then pairs/triples, bounded by `max_combos`.
    let n = winners.len();
    let mut combos: Vec<Vec<usize>> = Vec::new();
    if n >= 2 {
        let full: Vec<usize> = (0..n).collect();
        if !combo_has_paired_duplicate(&full) {
            combos.push(full);
        }
    }
    let mut subset_indices = Vec::new();
    fn gen_subsets(
        start: usize,
        n: usize,
        k: usize,
        cur: &mut Vec<usize>,
        out: &mut Vec<Vec<usize>>,
    ) {
        if cur.len() == k {
            out.push(cur.clone());
            return;
        }
        for i in start..n {
            cur.push(i);
            gen_subsets(i + 1, n, k, cur, out);
            cur.pop();
        }
    }
    for k in 2..n {
        let mut cur = Vec::new();
        gen_subsets(0, n, k, &mut cur, &mut subset_indices);
    }
    for s in subset_indices {
        if combos.len() >= max_combos {
            break;
        }
        if !combo_has_paired_duplicate(&s) && !combos.contains(&s) {
            combos.push(s);
        }
    }
    combos.truncate(max_combos);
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
        for &i in combo {
            let w = &winners[i];
            body.push_str(&format!("profileset.\"{ps_name}\"+={}={}\n", w.slot, w.simc_val));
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

#[derive(Clone, Debug)]
struct DropCandidate {
    id: u32,
    name: String,
    slot: String,
    inventory_type: u32,
    socket_count: usize,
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
        ("hunter", "survival") => &[6, 10],
        ("hunter", _) => &[2, 3, 18],
        ("rogue", "outlaw") => &[0, 4, 7, 13, 15],
        ("rogue", _) => &[15],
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
    #[derive(Deserialize)]
    struct Stat {
        id: u32,
    }
    #[derive(Deserialize)]
    struct Src {
        #[serde(rename = "instanceId", default)]
        instance: i64,
        #[serde(rename = "encounterId", default)]
        encounter: i64,
    }
    #[derive(Deserialize)]
    struct SocketInfo {
        #[serde(default)]
        sockets: Vec<serde_json::Value>,
    }
    #[derive(Deserialize)]
    struct Item {
        id: u32,
        name: String,
        #[serde(rename = "itemClass", default)]
        item_class: u32,
        #[serde(rename = "itemSubClass", default)]
        item_subclass: u32,
        #[serde(rename = "inventoryType", default)]
        inventory_type: u32,
        #[serde(rename = "hasSockets", default)]
        has_sockets: bool,
        #[serde(rename = "socketInfo", default)]
        socket_info: Option<SocketInfo>,
        #[serde(default)]
        stats: Vec<Stat>,
        #[serde(default)]
        sources: Vec<Src>,
        #[serde(default)]
        specs: Vec<u32>,
        #[serde(rename = "allowableClasses", default)]
        allowable_classes: Vec<u32>,
    }

    let inst_bytes = fs::read(rb_dir.join("rb_instances.json"))
        .map_err(|e| format!("read rb_instances.json: {e}"))?;
    let insts: Vec<Inst> =
        serde_json::from_slice(&inst_bytes).map_err(|e| format!("parse rb_instances.json: {e}"))?;
    let mut inst_meta: HashMap<i64, (String, String)> = HashMap::new();
    let mut enc_name: HashMap<(i64, i64), String> = HashMap::new();
    let mut active_raid_ids: HashSet<i64> = HashSet::new();
    let mut delve_ids: HashSet<i64> = HashSet::new();
    for i in &insts {
        inst_meta.insert(i.id, (i.name.clone(), i.kind.clone()));
        if i.kind.contains("raid") && i.id > 0 {
            active_raid_ids.insert(i.id);
        }
        if i.name.to_ascii_lowercase().contains("delve") {
            delve_ids.insert(i.id);
        }
        for e in &i.encounters {
            enc_name.insert((i.id, e.id), e.name.clone());
        }
    }

    let item_bytes = fs::read(rb_dir.join("rb_equippable-items.json"))
        .map_err(|e| format!("read rb_equippable-items.json: {e}"))?;
    let items: Vec<Item> = serde_json::from_slice(&item_bytes)
        .map_err(|e| format!("parse rb_equippable-items.json: {e}"))?;

    let primary_ok = spec_primary_stats(&parsed.class_token, &parsed.spec);
    let weapons_ok = spec_weapon_subclasses(&parsed.class_token, &parsed.spec);
    let any_primary: [u32; 7] = [3, 4, 5, 71, 72, 73, 74];
    let spec_id = engine::ksl::spec_id(&parsed.full_spec_display());
    let equipped_mh_id = parsed
        .equipped_items
        .iter()
        .find(|it| it.slot == "main_hand")
        .map(|it| it.id);
    let mut equipped_main_hand = None;

    let mut out = Vec::new();
    for it in items {
        if equipped_mh_id == Some(it.id) {
            equipped_main_hand = Some((it.inventory_type, it.item_subclass));
        }
        let Some(slot) = inv_type_to_slot(it.inventory_type) else {
            continue;
        };
        if !it.allowable_classes.is_empty() && !it.allowable_classes.contains(&parsed.class_id) {
            continue;
        }
        let has_my_primary = it.stats.iter().any(|s| primary_ok.contains(&s.id));
        let has_any_primary = it.stats.iter().any(|s| any_primary.contains(&s.id));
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

        let socket_count = it
            .socket_info
            .as_ref()
            .map(|si| si.sockets.len())
            .filter(|&n| n > 0)
            .unwrap_or_else(|| usize::from(it.has_sockets));

        // Find current-season M+ (-1), active raid, or delve source.
        let mut chosen_src: Option<(String, String)> = None;
        for s in &it.sources {
            if s.instance == -1 {
                let d_name = enc_name
                    .get(&(-1, s.encounter))
                    .cloned()
                    .unwrap_or_else(|| "Dungeon".into());
                let b_name = it
                    .sources
                    .iter()
                    .find(|x| x.instance == s.encounter)
                    .and_then(|x| enc_name.get(&(x.instance, x.encounter)).cloned());
                let boss = match b_name {
                    Some(b) => format!("{d_name} / {b}"),
                    None => d_name,
                };
                chosen_src = Some(("M+".into(), boss));
                break;
            }
            if active_raid_ids.contains(&s.instance) {
                let (r_name, _) = &inst_meta[&s.instance];
                let b_name = enc_name
                    .get(&(s.instance, s.encounter))
                    .cloned()
                    .unwrap_or_default();
                chosen_src = Some((r_name.clone(), b_name));
                break;
            }
            if delve_ids.contains(&s.instance) {
                let (d_name, _) = &inst_meta[&s.instance];
                chosen_src = Some((d_name.clone(), String::new()));
                break;
            }
        }
        if let Some((source, boss)) = chosen_src {
            out.push(DropCandidate {
                id: it.id,
                name: it.name,
                slot: slot.to_string(),
                inventory_type: it.inventory_type,
                socket_count,
                source,
                boss,
            });
        }
    }
    Ok(DroptimizerScan {
        candidates: out,
        equipped_main_hand,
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

/// Builds the SimulationCraft CLI arguments for a single stage.
pub fn build_stage_args(
    input_simc: &Path,
    tag: Tag,
    route_file: Option<&Path>,
    json2_out: &Path,
    sim_type: SimType,
) -> Vec<String> {
    let mut args = vec![input_simc.to_string_lossy().into_owned()];
    match tag {
        Tag::T1 => {
            args.push("fight_style=Patchwerk".into());
            args.push("desired_targets=1".into());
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
                args.push(rf.to_string_lossy().into_owned());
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
    // Apply mode-specific options cleanly for every stage (including DungeonRoute).
    match sim_type {
        SimType::QuickSim => {
            if tag == Tag::Route {
                args.push("iterations=200".into());
            } else {
                args.push("iterations=1000".into());
            }
        }
        SimType::StatWeights => {
            args.push("calculate_scale_factors=1".into());
            if tag == Tag::Route {
                args.push("iterations=400".into());
            } else {
                args.push("iterations=2000".into());
            }
        }
        SimType::TopGear | SimType::Droptimizer => {
            args.push("profileset_work_threads=2".into());
            if tag == Tag::Route {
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

/// Synchronized cancellation + child process ownership state.
/// Holding this single mutex across the final cancellation check, `Command::spawn()`, and
/// child registration makes app-close orphan-child races impossible.
#[derive(Default)]
pub(crate) struct RunnerChildState {
    pub(crate) cancelled: bool,
    pub(crate) child: Option<Child>,
}

pub(crate) type ChildPipes = (Option<ChildStdout>, Option<ChildStderr>);

/// Checks cancellation, spawns `cmd`, and registers the `Child` all under the same lock.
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
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    g.child = Some(child);
    Ok(Some((stdout, stderr)))
}

/// Marks the runner cancelled and synchronously kills + reaps any active child process.
pub(crate) fn cancel_and_reap(state: &Mutex<RunnerChildState>) {
    let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
    g.cancelled = true;
    if let Some(mut c) = g.child.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
}

fn is_cancelled(state: &Mutex<RunnerChildState>) -> bool {
    state.lock().unwrap_or_else(|e| e.into_inner()).cancelled
}

/// Handle for an active background SimulationCraft run.
/// Dropping this handle kills + reaps any active `simc` child process and removes staging files.
pub struct SimJobHandle {
    pub rx: Receiver<SimMsg>,
    state: Arc<Mutex<RunnerChildState>>,
    staging_dir: Arc<Mutex<Option<PathBuf>>>,
}

impl SimJobHandle {
    pub fn cancel(&self) {
        cancel_and_reap(&self.state);
    }

    #[cfg(test)]
    pub(crate) fn from_rx_for_test(rx: Receiver<SimMsg>) -> Self {
        Self {
            rx,
            state: Arc::new(Mutex::new(RunnerChildState::default())),
            staging_dir: Arc::new(Mutex::new(None)),
        }
    }
}

impl Drop for SimJobHandle {
    fn drop(&mut self) {
        self.cancel();
        if let Ok(mut guard) = self.staging_dir.lock()
            && let Some(dir) = guard.take()
        {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

pub fn start_local_sim(req: SimRequest, ctx: eframe::egui::Context) -> SimJobHandle {
    let (tx, rx) = channel();
    let state = Arc::new(Mutex::new(RunnerChildState::default()));
    let staging_slot: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));

    let c_state = state.clone();
    let c_staging = staging_slot.clone();

    std::thread::spawn(move || {
        run_local_sim(req, &c_state, &c_staging, &tx, &ctx);
        if let Ok(mut g) = c_staging.lock()
            && let Some(dir) = g.take()
        {
            let _ = fs::remove_dir_all(dir);
        }
        ctx.request_repaint();
    });

    SimJobHandle {
        rx,
        state,
        staging_dir: staging_slot,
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

/// Reads lines from `reader` using `read_until(b'\n')` + `String::from_utf8_lossy` so invalid
/// UTF-8 bytes never prematurely stop output reading or close the pipe early.
fn drain_lossy_lines<R: std::io::Read, F: FnMut(String)>(reader: R, mut on_line: F) {
    let mut buf_reader = BufReader::new(reader);
    let mut raw = Vec::new();
    loop {
        raw.clear();
        match buf_reader.read_until(b'\n', &mut raw) {
            Ok(0) => break,
            Ok(_) => {
                if raw.last() == Some(&b'\n') {
                    raw.pop();
                }
                if raw.last() == Some(&b'\r') {
                    raw.pop();
                }
                on_line(String::from_utf8_lossy(&raw).into_owned());
            }
            Err(_) => break,
        }
    }
}

enum StageRunOutcome {
    Done(std::process::ExitStatus),
    Cancelled,
    Failed(String),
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

    let shared_log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let t_out = stdout.map(|out| {
        let sl = shared_log.clone();
        std::thread::spawn(move || {
            drain_lossy_lines(out, |line| {
                if let Ok(mut g) = sl.lock() {
                    g.push(line);
                }
            });
        })
    });
    let t_err = stderr.map(|err| {
        let sl = shared_log.clone();
        std::thread::spawn(move || {
            drain_lossy_lines(err, |line| {
                if let Ok(mut g) = sl.lock() {
                    g.push(line);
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
                if let Some(mut c) = g.child.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                PollStep::Cancelled
            } else if let Some(c) = g.child.as_mut() {
                match c.try_wait() {
                    Ok(Some(st)) => {
                        g.child = None;
                        PollStep::Exited(st)
                    }
                    Ok(None) => PollStep::Running,
                    Err(e) => {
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
                    .map(|g| tail_lines(&g, 40))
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

    if let Some(h) = t_out {
        let _ = h.join();
    }
    if let Some(h) = t_err {
        let _ = h.join();
    }
    if let Ok(g) = shared_log.lock() {
        log_lines.extend(g.iter().cloned());
    }
    outcome
}

fn run_local_sim(
    req: SimRequest,
    state: &Arc<Mutex<RunnerChildState>>,
    staging_slot: &Arc<Mutex<Option<PathBuf>>>,
    tx: &Sender<SimMsg>,
    ctx: &eframe::egui::Context,
) {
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
    let stages = if req.stages.is_empty() {
        vec![Tag::T1, Tag::T5, Tag::Route]
    } else {
        req.stages.clone()
    };

    let rb_dir = req.root.join("shared").join("raidbots");
    let rb_opt = rb_dir
        .join("rb_equippable-items.json")
        .is_file()
        .then_some(rb_dir.as_path());
    let mut generated = match generate_simc_input(&req.parsed, req.sim_type, rb_opt, req.drop_ilvl)
    {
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
    let staging_dir = sims_dir.join(format!(".run-stage-{}-{nanos}", std::process::id()));
    if let Err(e) = fs::create_dir_all(&staging_dir) {
        let _ = tx.send(SimMsg::Failed {
            message: copy::ERR_SIM_PROCESS.into(),
            details: format!("create staging dir: {e}"),
        });
        return;
    }
    if let Ok(mut g) = staging_slot.lock() {
        *g = Some(staging_dir.clone());
    }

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
                staged_outputs.insert(tag, json2_stage);
            }
        }
    }

    // Top Gear Pass 2: combine top single-slot winners across distinct slots.
    if req.sim_type == SimType::TopGear && !is_cancelled(state) {
        let mut pass1_parsed = Vec::new();
        for (&tag, path) in &staged_outputs {
            if let Ok(st) = engine::simc_json::read_stage(path) {
                pass1_parsed.push((tag, st));
            }
        }
        if let Some(combo_gen) =
            build_top_gear_combo_pass(&req.parsed, &generated.meta, &pass1_parsed, 4, 12)
        {
            log_lines.push(format!(
                "Pass 2: evaluating {} Top Gear multi-slot combination{}",
                combo_gen.profileset_count,
                if combo_gen.profileset_count == 1 { "" } else { "s" }
            ));
            let combo_input = staging_dir.join(format!("{run_id}_combos.simc"));
            if fs::write(&combo_input, &combo_gen.simc_body).is_ok() {
                let mut combo_ok = true;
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
                        StageRunOutcome::Failed(_) => {
                            combo_ok = false;
                            break;
                        }
                        StageRunOutcome::Done(st) if st.success() && json2_combo.is_file() => {
                            combo_outputs.insert(tag, json2_combo);
                        }
                        StageRunOutcome::Done(_) => {
                            combo_ok = false;
                            break;
                        }
                    }
                }
                if combo_ok && combo_outputs.len() == staged_outputs.len() {
                    let mut merged_all = true;
                    for (&tag, combo_path) in &combo_outputs {
                        if let Some(base_path) = staged_outputs.get(&tag)
                            && let (Ok(b_txt), Ok(e_txt)) =
                                (fs::read_to_string(base_path), fs::read_to_string(combo_path))
                            && let Ok(merged) = merge_stage_json_profilesets(&b_txt, &e_txt)
                            && fs::write(base_path, merged).is_ok()
                        {
                            continue;
                        }
                        merged_all = false;
                        break;
                    }
                    if merged_all {
                        // Append Pass 2 combo profilesets into the published `.simc` input.
                        if let Some(pos) = combo_gen.simc_body.find("# Nem Sim Coach — Top Gear (Pass 2")
                        {
                            generated.simc_body.push('\n');
                            generated.simc_body.push_str(&combo_gen.simc_body[pos..]);
                        }
                    }
                }
            }
        }
    }

    // Atomically publish input .simc, optional _meta.json, and all completed stage JSONs.
    if let Err(e) = write_atomic_bytes(
        &sims_dir.join(format!("{run_id}.simc")),
        generated.simc_body.as_bytes(),
    ) {
        let _ = tx.send(SimMsg::Failed {
            message: copy::ERR_SIM_PROCESS.into(),
            details: format!("save .simc input: {e}"),
        });
        return;
    }
    if !generated.meta.is_empty() {
        match serde_json::to_vec_pretty(&generated.meta) {
            Ok(bytes) => {
                if let Err(e) =
                    write_atomic_bytes(&sims_dir.join(format!("{run_id}_meta.json")), &bytes)
                {
                    let _ = tx.send(SimMsg::Failed {
                        message: copy::ERR_SIM_PROCESS.into(),
                        details: format!("save meta json: {e}"),
                    });
                    return;
                }
            }
            Err(e) => {
                let _ = tx.send(SimMsg::Failed {
                    message: copy::ERR_SIM_PROCESS.into(),
                    details: format!("serialize meta json: {e}"),
                });
                return;
            }
        }
    }
    for (tag, src) in staged_outputs {
        let dst = out_dir.join(format!("{run_id}_{}.json", tag.code()));
        if let Err(e) = atomic_replace_file(&src, &dst) {
            let _ = tx.send(SimMsg::Failed {
                message: copy::ERR_SIM_PROCESS.into(),
                details: format!("publish stage {}: {e}", dst.display()),
            });
            return;
        }
    }

    let _ = tx.send(SimMsg::Completed {
        char_key: format!("{class_slug}/{char_slug}"),
        run_id,
        player: req.parsed.character_name,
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

        // Stage command args for all 5 tags — Route still preserves mode-specific options!
        let inp = Path::new("in.simc");
        let out = Path::new("out.json");
        let rf = Path::new("route.simc");
        assert!(build_stage_args(inp, Tag::T1, None, out, SimType::TopGear)
            .contains(&"desired_targets=1".to_string()));
        assert!(build_stage_args(inp, Tag::T5, None, out, SimType::TopGear)
            .contains(&"desired_targets=5".to_string()));
        assert!(build_stage_args(inp, Tag::T8, None, out, SimType::TopGear)
            .contains(&"desired_targets=8".to_string()));
        assert!(build_stage_args(inp, Tag::Slice, None, out, SimType::TopGear)
            .contains(&"fight_style=DungeonSlice".to_string()));
        let rt_tg = build_stage_args(inp, Tag::Route, Some(rf), out, SimType::TopGear);
        assert!(rt_tg.contains(&"route.simc".to_string()));
        assert!(rt_tg.contains(&"profileset_work_threads=2".to_string()));
        assert!(rt_tg.contains(&"target_error=0.3".to_string()));
        let rt_sw = build_stage_args(inp, Tag::Route, Some(rf), out, SimType::StatWeights);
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
        let pass2 = build_top_gear_combo_pass(&parsed, &pass1.meta, &[(Tag::T1, stage)], 4, 12)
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
        let pass2 = build_top_gear_combo_pass(&parsed, &tg.meta, &[(Tag::T1, stage)], 4, 12)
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
}
