//! Reads `.simc` input text: unified item-line parsing (`head=,id=...`) and profileset definitions.
use std::collections::BTreeMap;

/// One item as SimC writes it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ItemSpec {
    pub slot: String,
    pub id: u32,
    pub bonus_ids: Vec<u32>,
    pub ilevel: Option<u32>,
    pub enchant: Option<u32>,
    pub enchant_token: Option<String>,
    pub gems: Vec<u32>,
    pub gems_token: Option<String>,
    pub crafted_stats: Vec<u32>,
    pub crafting_quality: Option<u32>,
    pub drop_level: Option<u32>,
    pub context: Option<u32>,
    pub content_tuning: Option<u32>,
    pub redirected_base_stats: Option<u32>,
    pub embellishment: Option<String>,
    /// True iff the parsed line satisfied the strict allowlist rules (no forbidden characters,
    /// no whitespace-smuggled attributes, and all numeric fields valid).
    pub strict_valid: bool,
    /// The text after `slot=`.
    pub raw: String,
}

impl ItemSpec {
    /// Regenerates the canonical SimC value after `<slot>=` strictly from typed allowlisted fields.
    pub fn to_simc_value(&self) -> String {
        let mut out = format!(",id={}", self.id);
        if !self.bonus_ids.is_empty() {
            out.push_str(",bonus_id=");
            out.push_str(&join_u32(&self.bonus_ids));
        }
        if let Some(v) = self.enchant {
            out.push_str(&format!(",enchant_id={v}"));
        }
        if let Some(ref v) = self.enchant_token {
            out.push_str(&format!(",enchant={v}"));
        }
        if !self.gems.is_empty() {
            out.push_str(",gem_id=");
            out.push_str(&join_u32(&self.gems));
        }
        if let Some(ref v) = self.gems_token {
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

    /// Regenerates `<slot>=<canonical value>` strictly from typed allowlisted fields.
    pub fn to_simc_line(&self) -> String {
        format!("{}={}", self.slot, self.to_simc_value())
    }

    /// Returns `true` when this item carries an active embellishment (ignoring explicit `none`).
    pub fn has_active_embellishment(&self) -> bool {
        self.embellishment
            .as_deref()
            .is_some_and(|e| !e.eq_ignore_ascii_case("none"))
    }
}

pub(crate) fn join_u32(vals: &[u32]) -> String {
    vals.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join("/")
}

/// Canonical slot name: SimC accepts both singular and plural forms.
pub fn norm_slot(s: &str) -> String {
    match s {
        "shoulders" => "shoulder",
        "wrists" => "wrist",
        "ring1" => "finger1",
        "ring2" => "finger2",
        "mainhand" => "main_hand",
        "offhand" => "off_hand",
        other => other,
    }
    .to_string()
}

pub const SLOTS: [&str; 16] = [
    "head",
    "neck",
    "shoulder",
    "back",
    "chest",
    "wrist",
    "hands",
    "waist",
    "legs",
    "feet",
    "finger1",
    "finger2",
    "trinket1",
    "trinket2",
    "main_hand",
    "off_hand",
];

pub fn is_slot(s: &str) -> bool {
    SLOTS.contains(&norm_slot(s).as_str())
}

pub fn is_profile_slot(slot: &str) -> bool {
    is_slot(slot) || matches!(slot, "shirt" | "tabard")
}

pub(crate) fn has_forbidden_simc_chars(s: &str) -> bool {
    s.contains("$(")
        || s.contains("${")
        || s.contains('\0')
        || s.contains('"')
        || s.contains('\\')
        || s.chars().any(|c| c.is_control())
}

fn nums_lenient(v: &str) -> Vec<u32> {
    v.split(['/', ':'])
        .filter_map(|x| x.trim().parse().ok())
        .collect()
}

fn parse_u32_slash_list_strict(raw: &str) -> Option<Vec<u32>> {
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

fn is_valid_embellishment(v: &str) -> bool {
    (1..=64).contains(&v.len())
        && v.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
        && !v.contains("..")
}

fn is_valid_enchant_token(v: &str) -> bool {
    (1..=64).contains(&v.len())
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+'))
}

fn is_valid_gems_token(v: &str) -> bool {
    (1..=128).contains(&v.len())
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+' | b'/' | b':'))
        && !v.contains("..")
}

/// Single unified item-line parser backing both lenient `.simc` reading (`parse_item_line`)
/// and strict allowlist validation (`parse_strict_item_line` / `ValidatedItem`).
fn parse_item_line_inner(line: &str, strict: bool, allow_cosmetic_slots: bool) -> Option<ItemSpec> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut strict_valid = !has_forbidden_simc_chars(trimmed);
    if strict && !strict_valid {
        return None;
    }
    let (raw_slot, rest) = trimmed.split_once('=')?;
    let raw_slot = raw_slot.trim();
    if raw_slot.chars().any(char::is_whitespace) {
        strict_valid = false;
        if strict {
            return None;
        }
    }
    let slot = norm_slot(&raw_slot.to_ascii_lowercase());
    let slot_ok = if allow_cosmetic_slots {
        is_profile_slot(&slot)
    } else {
        is_slot(&slot)
    };
    if !slot_ok || rest.trim().is_empty() {
        return None;
    }

    let mut it = ItemSpec {
        slot,
        raw: rest.trim().to_string(),
        ..Default::default()
    };
    let mut ilevel_explicit = false;

    for (idx, raw_part) in rest.split(',').enumerate() {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((k, v)) = part.split_once('=') else {
            // Position 0 may be an optional item name token before the first comma (e.g.
            // `neck=Item Name,id=251142,...`). Reject any later segment containing whitespace.
            if idx != 0 && part.chars().any(char::is_whitespace) {
                strict_valid = false;
                if strict {
                    return None;
                }
            }
            continue;
        };
        if k.chars().any(char::is_whitespace) || v.chars().any(char::is_whitespace) {
            strict_valid = false;
            if strict {
                return None;
            }
        }
        let k_trim = k.trim();
        let v_trim = v.trim();
        if v_trim.is_empty() {
            continue;
        }
        match k_trim.to_ascii_lowercase().as_str() {
            "id" => {
                if let Ok(n) = v_trim.parse::<u32>() {
                    it.id = n;
                } else {
                    return None;
                }
            }
            "bonus_id" => match parse_u32_slash_list_strict(v_trim) {
                Some(list) => it.bonus_ids = list,
                None => {
                    strict_valid = false;
                    if strict {
                        return None;
                    }
                    it.bonus_ids = nums_lenient(v_trim);
                }
            },
            "enchant_id" => match v_trim.parse::<u32>() {
                Ok(n) => it.enchant = Some(n),
                Err(_) => {
                    strict_valid = false;
                    if strict {
                        return None;
                    }
                }
            },
            "gem_id" => match parse_u32_slash_list_strict(v_trim) {
                Some(list) => it.gems = list,
                None => {
                    strict_valid = false;
                    if strict {
                        return None;
                    }
                    it.gems = nums_lenient(v_trim);
                }
            },
            "ilevel" => match v_trim.parse::<u32>() {
                Ok(n) => {
                    it.ilevel = Some(n);
                    ilevel_explicit = true;
                }
                Err(_) => {
                    strict_valid = false;
                    if strict {
                        return None;
                    }
                }
            },
            "item_level" => match v_trim.parse::<u32>() {
                Ok(n) => {
                    if !ilevel_explicit && it.ilevel.is_none() {
                        it.ilevel = Some(n);
                    }
                }
                Err(_) => {
                    strict_valid = false;
                    if strict {
                        return None;
                    }
                }
            },
            "crafted_stats" => match parse_u32_slash_list_strict(v_trim) {
                Some(list) => it.crafted_stats = list,
                None => {
                    strict_valid = false;
                    if strict {
                        return None;
                    }
                    it.crafted_stats = nums_lenient(v_trim);
                }
            },
            "crafting_quality" => match v_trim.parse::<u32>() {
                Ok(n) => it.crafting_quality = Some(n),
                Err(_) => {
                    strict_valid = false;
                    if strict {
                        return None;
                    }
                }
            },
            "drop_level" => match v_trim.parse::<u32>() {
                Ok(n) => it.drop_level = Some(n),
                Err(_) => {
                    strict_valid = false;
                    if strict {
                        return None;
                    }
                }
            },
            "context" => match v_trim.parse::<u32>() {
                Ok(n) => it.context = Some(n),
                Err(_) => {
                    strict_valid = false;
                    if strict {
                        return None;
                    }
                }
            },
            "content_tuning" => match v_trim.parse::<u32>() {
                Ok(n) => it.content_tuning = Some(n),
                Err(_) => {
                    strict_valid = false;
                    if strict {
                        return None;
                    }
                }
            },
            "redirected_base_stats" => match v_trim.parse::<u32>() {
                Ok(n) => it.redirected_base_stats = Some(n),
                Err(_) => {
                    strict_valid = false;
                    if strict {
                        return None;
                    }
                }
            },
            "embellishment" => {
                if is_valid_embellishment(v_trim) {
                    it.embellishment = Some(v_trim.to_string());
                }
            }
            "enchant" => {
                if is_valid_enchant_token(v_trim) {
                    it.enchant_token = Some(v_trim.to_string());
                }
            }
            "gems" if is_valid_gems_token(v_trim) => {
                it.gems_token = Some(v_trim.to_string());
            }
            _ => {}
        }
    }
    if it.id == 0 {
        return None;
    }
    it.strict_valid = strict_valid;
    Some(it)
}

/// Parses `head=,id=1,bonus_id=2/3,...` for combat gear slots, populating all typed fields and
/// setting `strict_valid` according to the strict allowlist rules. Returns `None` for non-item lines.
pub fn parse_item_line(line: &str) -> Option<ItemSpec> {
    parse_item_line_inner(line, false, false)
}

/// Strictly parses one `/simc` gear slot line (including `shirt` / `tabard`) into an allowlisted
/// `ItemSpec` with canonical `raw` regenerated from typed fields.
pub fn parse_strict_item_line(line: &str) -> Option<ItemSpec> {
    let mut it = parse_item_line_inner(line, true, true)?;
    it.raw = it.to_simc_value();
    Some(it)
}

/// Everything a profileset changes against the baseline.
#[derive(Clone, Debug, Default)]
pub struct ProfilesetDef {
    pub name: String,
    /// The `#` comment directly above the definition, if any.
    pub label: Option<String>,
    pub items: Vec<ItemSpec>,
    pub talents: Option<String>,
    pub other: Vec<String>,
}

/// Parses every `profileset."name"+=...` line. Order of first appearance is kept.
pub fn parse_profilesets(text: &str) -> Vec<ProfilesetDef> {
    let mut order: Vec<String> = Vec::new();
    let mut map: BTreeMap<String, ProfilesetDef> = BTreeMap::new();
    let mut last_comment: Option<String> = None;
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if let Some(c) = t.strip_prefix('#') {
            let c = c.trim().trim_start_matches('#').trim();
            last_comment = (!c.is_empty()).then(|| c.to_string());
            continue;
        }
        let Some(rest) = t.strip_prefix("profileset.") else {
            last_comment = None;
            continue;
        };
        let (name, value) = if let Some(r) = rest.strip_prefix('"') {
            let Some(end) = r.find('"') else { continue };
            (&r[..end], &r[end + 1..])
        } else {
            match rest.find(['+', '=']) {
                Some(i) => (&rest[..i], &rest[i..]),
                None => continue,
            }
        };
        let value = value
            .strip_prefix("+=")
            .or_else(|| value.strip_prefix('='))
            .unwrap_or(value)
            .trim();
        let def = map.entry(name.to_string()).or_insert_with(|| {
            order.push(name.to_string());
            ProfilesetDef {
                name: name.to_string(),
                label: last_comment.clone(),
                ..Default::default()
            }
        });
        last_comment = None;
        if let Some(item) = parse_item_line(value) {
            def.items.push(item);
        } else if let Some(t) = value.strip_prefix("talents=") {
            def.talents = Some(t.to_string());
        } else {
            def.other.push(value.to_string());
        }
    }
    order.into_iter().filter_map(|n| map.remove(&n)).collect()
}

/// An item line in a character profile with the name comment SimC writes above it.
#[derive(Clone, Debug)]
pub struct ProfileItem {
    pub item: ItemSpec,
    /// `Pendant of Malefic Fury` from `# Pendant of Malefic Fury (341)`.
    pub name: Option<String>,
    pub ilevel: Option<u32>,
}

/// Splits `Name (341)` into name and item level.
pub fn split_name_ilvl(c: &str) -> (String, Option<u32>) {
    let c = c.trim();
    if let Some(open) = c.rfind(" (")
        && c.ends_with(')')
        && let Ok(n) = c[open + 2..c.len() - 1].parse::<u32>()
    {
        return (c[..open].trim().to_string(), Some(n));
    }
    (c.to_string(), None)
}

/// Equipped items of a SimC profile (uncommented item lines).
pub fn parse_equipped(text: &str) -> Vec<ProfileItem> {
    let mut out = Vec::new();
    let mut last: Option<String> = None;
    for line in text.lines() {
        let t = line.trim();
        if let Some(c) = t.strip_prefix('#') {
            last = Some(c.trim().to_string());
            continue;
        }
        if let Some(item) = parse_item_line(t) {
            let (name, ilevel) = match &last {
                Some(c) => {
                    let (n, l) = split_name_ilvl(c);
                    (Some(n), l)
                }
                None => (None, None),
            };
            out.push(ProfileItem { item, name, ilevel });
        }
        last = None;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_line() {
        let it = parse_item_line(
            "finger1=,id=158366,bonus_id=6652/12854/13668,enchant_id=7967,gem_id=240900,ilevel=334",
        )
        .unwrap();
        assert_eq!(it.slot, "finger1");
        assert_eq!(it.id, 158366);
        assert_eq!(it.bonus_ids, vec![6652, 12854, 13668]);
        assert_eq!(it.enchant, Some(7967));
        assert_eq!(it.gems, vec![240900]);
        assert_eq!(it.ilevel, Some(334));
        assert!(it.strict_valid);
        assert_eq!(
            it.to_simc_line(),
            "finger1=,id=158366,bonus_id=6652/12854/13668,enchant_id=7967,gem_id=240900,ilevel=334"
        );
        assert!(parse_item_line("talents=ABC").is_none());
        assert_eq!(parse_item_line("shoulders=,id=5").unwrap().slot, "shoulder");

        // Named item + whitespace around commas stays strictly valid and regenerates cleanly.
        let named = parse_item_line(
            "neck=Pendant of Malefic Fury, id=251142, ilevel=341, embellishment=arcanoweave_lining",
        )
        .unwrap();
        assert!(named.strict_valid);
        assert_eq!(
            named.to_simc_line(),
            "neck=,id=251142,ilevel=341,embellishment=arcanoweave_lining"
        );

        // Smuggled attribute inside position-0 token flips strict_valid=false.
        let smuggled = parse_item_line("head=Bad html=evil.html,id=12345").unwrap();
        assert!(!smuggled.strict_valid);
        assert!(parse_strict_item_line("head=Bad html=evil.html,id=12345").is_none());

        // `item_level=` acts as a fallback alias; `ilevel=` always wins regardless of order.
        let fallback = parse_strict_item_line("head=,id=251142,item_level=321").unwrap();
        assert_eq!(fallback.ilevel, Some(321));
        let ilevel_first =
            parse_strict_item_line("head=,id=251142,ilevel=334,item_level=321").unwrap();
        assert_eq!(ilevel_first.ilevel, Some(334));
        let item_level_first =
            parse_strict_item_line("head=,id=251142,item_level=321,ilevel=334").unwrap();
        assert_eq!(item_level_first.ilevel, Some(334));
    }

    #[test]
    fn profilesets_with_labels() {
        let text = "# 1. Head: Miststalker's Cowl\n\
profileset.\"bag_head\"+=head=,id=271510,bonus_id=1/2\n\
\n\
profileset.\"combo\"+=finger1=,id=1\n\
profileset.\"combo\"+=finger2=,id=2\n\
profileset.\"tal\"+=talents=XYZ\n";
        let defs = parse_profilesets(text);
        assert_eq!(defs.len(), 3);
        assert_eq!(
            defs[0].label.as_deref(),
            Some("1. Head: Miststalker's Cowl")
        );
        assert_eq!(defs[1].items.len(), 2);
        assert_eq!(defs[1].label, None);
        assert_eq!(defs[2].talents.as_deref(), Some("XYZ"));
    }

    #[test]
    fn equipped() {
        let text = "# Pendant of Malefic Fury (341)\nneck=,id=251142,gem_id=240983\n# head=,id=9\n";
        let eq = parse_equipped(text);
        assert_eq!(eq.len(), 1);
        assert_eq!(eq[0].name.as_deref(), Some("Pendant of Malefic Fury"));
        assert_eq!(eq[0].ilevel, Some(341));
    }
}
