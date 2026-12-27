//! Pure deterministic WoW `/simc` profile parser, safe slug generator, spec support checks,
//! and 40-spec gear/weapon/embellishment legality rules.
use crate::simc_input::{self, ItemSpec, has_forbidden_simc_chars};
use crate::weekly_plan::MistcrestBalances;
pub use crate::wow::{WOW_CLASSES, WowClass, lookup_class};
use crate::wow::{fnv1a_64, lookup_spec};
use std::collections::HashMap;

/// Verbatim user-facing error for invalid `/simc` import text.
pub const ERR_INVALID_SIMC: &str = "That doesn't look like valid /simc output. Type /simc in WoW, copy the full text, and paste it here.";

const EMBELLISHMENT_LIMIT_CATEGORY: u32 = 512;
const EMBELLISHMENT_LIMIT_MAX: u32 = 2;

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
            enchant_token: self.enchant.clone(),
            gems: self.gem_ids.clone(),
            gems_token: self.gems.clone(),
            crafted_stats: self.crafted_stats.clone(),
            crafting_quality: self.crafting_quality,
            drop_level: self.drop_level,
            context: self.context,
            content_tuning: self.content_tuning,
            redirected_base_stats: self.redirected_base_stats,
            embellishment: self.embellishment.clone(),
            strict_valid: true,
            raw: self.to_simc_value(),
        }
    }
}

pub(crate) fn join_u32(vals: &[u32]) -> String {
    simc_input::join_u32(vals)
}

/// Validates a WoW talent export string (strict ASCII base64/URL-safe token, no whitespace).
pub fn is_valid_talent_string(s: &str) -> bool {
    (1..=256).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-'))
        && !s.contains("..")
}

/// Strictly parses one `/simc` gear slot line into a typed `ValidatedItem` via the unified
/// `engine::simc_input` parser.
pub fn parse_validated_item_line(line: &str) -> Option<ValidatedItem> {
    let spec = simc_input::parse_strict_item_line(line)?;
    Some(ValidatedItem {
        slot: spec.slot,
        id: spec.id,
        bonus_ids: spec.bonus_ids,
        enchant_id: spec.enchant,
        enchant: spec.enchant_token,
        gem_ids: spec.gems,
        gems: spec.gems_token,
        ilevel: spec.ilevel,
        crafted_stats: spec.crafted_stats,
        crafting_quality: spec.crafting_quality,
        drop_level: spec.drop_level,
        context: spec.context,
        content_tuning: spec.content_tuning,
        redirected_base_stats: spec.redirected_base_stats,
        embellishment: spec.embellishment,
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
    pub loot_spec: Option<String>,
    pub upgrade_currencies: Option<MistcrestBalances>,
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
    pub vault_items: Vec<BagItem>,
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
        out.push_str(&format!(
            "{}=\"{}\"\n",
            self.class_token, self.character_name
        ));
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
    let ok = v
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'=' | b'/'));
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParseSection {
    Normal,
    Bags,
    WeeklyVault,
}

fn map_vault_slot_token(raw_slot: &str) -> &str {
    match raw_slot {
        "finger" | "fingers" | "ring" | "rings" => "finger1",
        "trinket" | "trinkets" => "trinket1",
        "weapon" | "weapons" | "one_hand" | "two_hand" | "ranged" => "main_hand",
        "shield" => "off_hand",
        "cloak" | "cape" => "back",
        "helm" | "helmet" => "head",
        "gloves" => "hands",
        "belt" => "waist",
        "boots" => "feet",
        "bracer" | "bracers" => "wrist",
        other => other,
    }
}

/// Strictly parses one Great Vault item line, accepting both numbered SimC addon slots
/// (`finger1`, `trinket1`, `main_hand`, `off_hand`, etc.) and bare Vault slot tokens
/// (`finger`, `ring`, `trinket`, `weapon`, plus common plural/alias forms) without relaxing
/// equipped-slot validation.
fn parse_vault_item_line(line: &str) -> Option<ValidatedItem> {
    let trimmed = line.trim();
    let (raw_slot, rest) = trimmed.split_once('=')?;
    let raw_slot = raw_slot.trim();
    if raw_slot.is_empty() || raw_slot.chars().any(char::is_whitespace) {
        return None;
    }
    let low = raw_slot.to_ascii_lowercase();
    let mapped = map_vault_slot_token(&low);
    if mapped == low {
        parse_validated_item_line(trimmed)
    } else {
        parse_validated_item_line(&format!("{mapped}={rest}"))
    }
}

fn bag_item_from_validated(validated: ValidatedItem, last_comment: Option<&str>) -> BagItem {
    let (name, ilvl_from_comment) = last_comment
        .map(simc_input::split_name_ilvl)
        .map(|(n, l)| ((!n.is_empty()).then_some(n), l))
        .unwrap_or((None, None));
    let ilevel = validated.ilevel.or(ilvl_from_comment);
    let item_spec = validated.to_item_spec();
    BagItem {
        name,
        ilevel,
        item: validated,
        spec: item_spec,
    }
}

/// Parses manually pasted Great Vault item lines (commented or uncommented, numbered or bare
/// Vault slots, optional `# Name (ilvl)` comments and `### Weekly Reward Choices` headers).
pub fn parse_vault_text(raw: &str) -> Vec<BagItem> {
    let text = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    let mut items = Vec::new();
    let mut last_comment: Option<String> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim_start_matches('\u{FEFF}').trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("###") {
            last_comment = None;
            continue;
        }
        if let Some(comment_body) = line.strip_prefix('#') {
            let trimmed = comment_body.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                last_comment = None;
                continue;
            }
            if let Some(validated) = parse_vault_item_line(trimmed) {
                items.push(bag_item_from_validated(validated, last_comment.as_deref()));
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
        if let Some(validated) = parse_vault_item_line(line) {
            items.push(bag_item_from_validated(validated, last_comment.as_deref()));
        }
        last_comment = None;
    }

    items
}

fn normalize_loot_spec_token(class_token: &str, raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('"').trim();
    if trimmed.is_empty() || has_forbidden_simc_chars(trimmed) {
        return None;
    }
    let normalized: String = trimmed
        .to_ascii_lowercase()
        .chars()
        .map(|c| if matches!(c, ' ' | '-') { '_' } else { c })
        .collect();
    lookup_spec(class_token, &normalized).map(|s| s.spec_token.to_string())
}

/// Parses and validates WoW `/simc` addon text into strict typed single-actor structs.
/// Strips any leading UTF-8 BOM, rejects template expansions (`$(...)`), ignores multi-actor
/// declarations, bare includes, and any non-allowlisted directives.
pub fn parse_simc_text(text: &str) -> Result<ParsedSimc, String> {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let mut found_class: Option<WowClass> = None;
    let mut char_name = String::new();
    let mut spec = String::new();
    let mut loot_spec_raw: Option<String> = None;
    let mut upgrade_currencies: Option<MistcrestBalances> = None;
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
    let mut vault_items: Vec<BagItem> = Vec::new();
    let mut section = ParseSection::Normal;
    let mut last_comment: Option<String> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim_start_matches('\u{FEFF}').trim();
        if line.is_empty() {
            continue;
        }
        if let Some(comment_body) = line.strip_prefix('#') {
            // Check section headers first (`End of Weekly Reward Choices` MUST precede
            // `Weekly Reward Choices` per WP-N1).
            let header = line.trim_start_matches('#').trim();
            let header_low = header.to_ascii_lowercase();
            if header_low.starts_with("end of weekly reward choices") {
                section = ParseSection::Normal;
                last_comment = None;
                continue;
            }
            if header_low.starts_with("weekly reward choices") {
                section = ParseSection::WeeklyVault;
                last_comment = None;
                continue;
            }
            if header_low.starts_with("gear from bags") {
                section = ParseSection::Bags;
                last_comment = None;
                continue;
            }
            if line.starts_with("###") {
                section = ParseSection::Normal;
                last_comment = None;
                continue;
            }

            let trimmed = comment_body.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                last_comment = None;
                continue;
            }

            // Commented metadata directives emitted by the SimulationCraft addon.
            if let Some((ck, cv)) = trimmed.split_once('=') {
                let ck_low = ck.trim().to_ascii_lowercase();
                if ck_low == "loot_spec" {
                    loot_spec_raw = Some(cv.trim().to_string());
                    last_comment = None;
                    continue;
                }
                if ck_low == "upgrade_currencies" {
                    if let Some(bal) = MistcrestBalances::parse_upgrade_currencies(cv) {
                        upgrade_currencies = Some(bal);
                    }
                    last_comment = None;
                    continue;
                }
            }

            if section == ParseSection::WeeklyVault {
                if let Some(validated) = parse_vault_item_line(trimmed) {
                    vault_items.push(bag_item_from_validated(validated, last_comment.as_deref()));
                    last_comment = None;
                } else {
                    last_comment = Some(trimmed.to_string());
                }
            } else if let Some(validated) = parse_validated_item_line(trimmed) {
                // Commented bag item line like `# head=,id=271510,...`
                bag_items.push(bag_item_from_validated(validated, last_comment.as_deref()));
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
                "loot_spec" => {
                    loot_spec_raw = Some(val.to_string());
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
        return Err(ERR_INVALID_SIMC.into());
    };
    let equipped_count = equipped_items.len();
    if char_name.is_empty() || (equipped_count == 0 && spec.is_empty()) {
        return Err(ERR_INVALID_SIMC.into());
    }

    let avg_ilvl = if equipped_ilvls.is_empty() {
        None
    } else {
        let sum: u64 = equipped_ilvls.iter().map(|&x| x as u64).sum();
        Some((sum as f64 / equipped_ilvls.len() as f64).round() as u32)
    };
    let loot_spec = loot_spec_raw
        .as_deref()
        .and_then(|raw| normalize_loot_spec_token(wc.token, raw));

    Ok(ParsedSimc {
        class_token: wc.token.to_string(),
        class_display: wc.display.to_string(),
        class_id: wc.class_id,
        armor_subclass: wc.armor_subclass,
        character_name: char_name,
        spec,
        loot_spec,
        upgrade_currencies,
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
        vault_items,
    })
}

/// Regenerates a strictly allowlisted single-actor `.simc` profile from pasted text.
/// Arbitrary raw lines, includes, template expansions, file-writing directives, and extra actors
/// are never forwarded.
pub fn sanitize_simc_profile(raw: &str) -> Result<String, String> {
    parse_simc_text(raw).map(|p| p.render_simc())
}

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
pub enum WeaponHandedness {
    OneHand,
    TwoHand,
    Unknown,
}

pub fn is_two_handed_weapon(inv: u32, sub: u32) -> bool {
    inv == 17 || inv == 15 || (inv == 26 && sub != 19)
}

pub fn spec_always_two_handed(class_token: &str, spec: &str) -> bool {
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
pub fn classify_bag_weapon(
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

pub fn paired_slot(slot: &str) -> Option<&'static str> {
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
pub fn loadout_violates_constraints(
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
pub fn socketable_slot_cap(slot: &str) -> usize {
    match slot {
        "head" | "wrist" | "waist" => 1,
        "neck" => 2,
        _ => 0,
    }
}

pub fn spec_primary_stats(class_token: &str, spec: &str) -> &'static [u32] {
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

pub fn spec_dual_wields(class_token: &str, spec: &str) -> bool {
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

pub fn spec_uses_shield(class_token: &str, spec: &str) -> bool {
    matches!(
        (class_token, spec),
        ("warrior", "protection")
            | ("paladin", "protection" | "holy")
            | ("shaman", "elemental" | "restoration")
    )
}

pub fn spec_uses_caster_offhand(class_token: &str, spec: &str) -> bool {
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

pub fn spec_weapon_subclasses(class_token: &str, spec: &str) -> &'static [u32] {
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

pub fn inv_type_to_slot(inv: u32) -> Option<&'static str> {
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

pub fn parse_season_number(name: &str) -> Option<u32> {
    let low = name.to_ascii_lowercase();
    let after = low.split("season").nth(1)?.trim_start();
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u32>().ok()
}

/// Returns `true` when Droptimizer or Top Gear may safely generate `off_hand` candidates against
/// the character's currently equipped weapons.
///
/// - Fury Warriors (Titan's Grip) can always dual-wield into `off_hand`.
/// - For all other specs:
///   - A confirmed 2H (`inventoryType == 17`) or 2H ranged (`15`, or `26` non-Wand) `main_hand`
///     always blocks `off_hand` candidates so SimC never crashes (exit 40/80) or sims 2H+OH.
///   - A confirmed 1H (`13`, `21`, or Wand `26`/`19`) `main_hand` allows `off_hand` candidates.
///   - Otherwise, an already-equipped `off_hand` allows `off_hand` candidates.
///   - If `off_hand` is absent and `main_hand` is an unknown/crafted ID not in Raidbots data,
///     `off_hand` candidates are skipped conservatively so crafted 2H weapons never break sims.
pub fn allow_droptimizer_off_hand(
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
            ERR_INVALID_SIMC
        );
        assert_eq!(parse_simc_text("").unwrap_err(), ERR_INVALID_SIMC);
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
    fn s4_non_latin_and_accented_names_parse_and_do_not_collide_while_ascii_is_unchanged() {
        assert_eq!(safe_slug("Nemreaper").unwrap(), "nemreaper");
        assert_eq!(safe_slug("Sub_Trickster-1").unwrap(), "sub_trickster_1");
        assert_eq!(safe_slug("frost_Nemreaper").unwrap(), "frost_nemreaper");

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

        let frost_a = safe_slug("frost_Артас").unwrap();
        let frost_b = safe_slug("frost_Сильвана").unwrap();
        assert!(frost_a.starts_with("frost_"));
        assert!(frost_b.starts_with("frost_"));
        assert_ne!(frost_a, frost_b);
        assert_ne!(frost_a, "frost");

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
    fn s6_devourer_demon_hunter_primary_stats_and_spec_id() {
        let dev_stats = spec_primary_stats("demonhunter", "devourer");
        assert!(
            dev_stats.contains(&5),
            "Devourer DH must accept Intellect (5)"
        );
        assert!(
            !dev_stats.contains(&3),
            "Devourer DH must not accept Agility (3)"
        );

        let havoc_stats = spec_primary_stats("demonhunter", "havoc");
        assert!(havoc_stats.contains(&3));
        assert!(!havoc_stats.contains(&5));

        let parsed = parse_simc_text(
            "demonhunter=\"Voidblade\"\nlevel=90\nspec=devourer\nhead=,id=100,ilevel=330\n",
        )
        .unwrap();
        assert_eq!(parsed.full_spec_display(), "Devourer Demon Hunter");
        assert_eq!(crate::ksl::spec_id(&parsed.full_spec_display()), Some(1480));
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
    }

    #[test]
    fn b1_parse_simc_unusual_inputs_bom_crlf_unicode_and_truncated_lines() {
        let with_bom = "\u{FEFF}rogue=\"José\"\r\nlevel=90\r\nspec=subtlety\r\n# Broken item\r\nhead=,id=notanumber\r\nneck=,id=251142,ilevel=341\r\n";
        let parsed = parse_simc_text(with_bom).unwrap();
        assert_eq!(parsed.character_name, "José");
        assert_eq!(parsed.equipped_count, 1);
        assert_eq!(parsed.equipped_items[0].slot, "neck");
        assert!(parsed.char_slug().is_ok());

        assert!(parse_simc_text("rogue=\"\"").is_err());
        assert!(parse_simc_text("rogue=\"Lonely\"\nlevel=90\n").is_err());
    }

    #[test]
    fn weekly_vault_section_separates_from_bags_handles_end_header_and_bare_slots() {
        let simc = r#"
rogue="Nemreaper"
level=90
spec=subtlety
# loot_spec=outlaw
# upgrade_currencies=c:1792:13373/c:3442:112/c:3443:171/c:3444:121/c:3445:368/c:3446:61/i:274476:7
head=,id=251001,bonus_id=12842,ilevel=308
finger1=,id=251002,ilevel=321

### Gear from Bags
# Bag Boots (315)
# feet=,id=251010,bonus_id=12844

### Weekly Reward Choices
# Vault Numbered Ring (334)
# finger1=,id=251020,bonus_id=12854
# Vault Bare Ring (331)
# ring=,id=251021,bonus_id=12853
# Vault Bare Trinket (334)
# trinket=,id=251022,item_level=334
# Vault Bare Weapon (334)
# weapon=,id=251023,bonus_id=12854
# Vault Off-Hand (328)
# off_hand=,id=251024,bonus_id=12852
### End of Weekly Reward Choices

### Gear from Bags
# Post-Vault Bag Helm (321)
# head=,id=251030,ilevel=321
"#;
        let parsed = parse_simc_text(simc).unwrap();
        assert_eq!(parsed.spec, "subtlety");
        assert_eq!(parsed.loot_spec.as_deref(), Some("outlaw"));

        let bal = parsed.upgrade_currencies.expect("mistcrests parsed");
        assert_eq!(bal.adventurer, 112);
        assert_eq!(bal.veteran, 171);
        assert_eq!(bal.champion, 121);
        assert_eq!(bal.hero, 368);
        assert_eq!(bal.myth, 61);

        // Vault items MUST NOT leak into bag_items, and post-End bags MUST stay in bag_items.
        assert_eq!(parsed.bag_items.len(), 2);
        assert_eq!(parsed.bag_items[0].item.id, 251010);
        assert_eq!(parsed.bag_items[1].item.id, 251030);

        assert_eq!(parsed.vault_items.len(), 5);
        assert_eq!(parsed.vault_items[0].item.slot, "finger1");
        assert_eq!(
            parsed.vault_items[0].name.as_deref(),
            Some("Vault Numbered Ring")
        );
        assert_eq!(parsed.vault_items[0].ilevel, Some(334));

        assert_eq!(parsed.vault_items[1].item.slot, "finger1");
        assert_eq!(parsed.vault_items[1].ilevel, Some(331));

        assert_eq!(parsed.vault_items[2].item.slot, "trinket1");
        assert_eq!(parsed.vault_items[2].ilevel, Some(334));

        assert_eq!(parsed.vault_items[3].item.slot, "main_hand");
        assert_eq!(parsed.vault_items[4].item.slot, "off_hand");

        // Equipped strict slot parser remains strict (bare `ring=` / `weapon=` rejected).
        assert!(parse_validated_item_line("ring=,id=251021,ilevel=331").is_none());
        assert!(parse_validated_item_line("weapon=,id=251023,ilevel=334").is_none());
    }

    #[test]
    fn parse_vault_text_handles_manual_commented_and_uncommented_paste_and_uncommented_loot_spec() {
        let manual = r#"
### Weekly Reward Choices
# Mythic Band (334)
# finger=,id=300001,bonus_id=12854
# Mythic Trinket (334)
trinket=,id=300002,item_level=334
### End of Weekly Reward Choices
"#;
        let items = parse_vault_text(manual);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].item.slot, "finger1");
        assert_eq!(items[0].name.as_deref(), Some("Mythic Band"));
        assert_eq!(items[0].ilevel, Some(334));
        assert_eq!(items[1].item.slot, "trinket1");
        assert_eq!(items[1].ilevel, Some(334));

        // Uncommented loot_spec + invalid loot_spec ignored
        let p = parse_simc_text(
            "hunter=\"Nemranger\"\nlevel=90\nspec=marksmanship\nloot_spec=Beast Mastery\nhead=,id=100,ilevel=330\n",
        )
        .unwrap();
        assert_eq!(p.spec, "marksmanship");
        assert_eq!(p.loot_spec.as_deref(), Some("beast_mastery"));

        let bad_ls = parse_simc_text(
            "hunter=\"Nemranger\"\nlevel=90\nspec=marksmanship\n# loot_spec=subtlety\nhead=,id=100,ilevel=330\n",
        )
        .unwrap();
        assert_eq!(bad_ls.loot_spec, None);
    }
}
