//! Reads `.simc` input text: item lines (`head=,id=...`) and profileset definitions.
use std::collections::BTreeMap;

/// One item as SimC writes it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ItemSpec {
    pub slot: String,
    pub id: u32,
    pub bonus_ids: Vec<u32>,
    pub ilevel: Option<u32>,
    pub enchant: Option<u32>,
    pub gems: Vec<u32>,
    pub crafted_stats: Vec<u32>,
    pub embellishment: Option<String>,
    /// The text after `slot=`.
    pub raw: String,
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

fn nums(v: &str) -> Vec<u32> {
    v.split(['/', ':'])
        .filter_map(|x| x.trim().parse().ok())
        .collect()
}

/// Parses `head=,id=1,bonus_id=2/3,...`. Returns None for non-item lines.
pub fn parse_item_line(line: &str) -> Option<ItemSpec> {
    let (slot, rest) = line.split_once('=')?;
    let slot = slot.trim();
    if !is_slot(slot) {
        return None;
    }
    let mut it = ItemSpec {
        slot: norm_slot(slot),
        raw: rest.trim().to_string(),
        ..Default::default()
    };
    for part in rest.split(',') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        match k.trim() {
            "id" => it.id = v.trim().parse().ok()?,
            "bonus_id" => it.bonus_ids = nums(v),
            "ilevel" => it.ilevel = v.trim().parse().ok(),
            "enchant_id" => it.enchant = v.trim().parse().ok(),
            "gem_id" => it.gems = nums(v),
            "crafted_stats" => it.crafted_stats = nums(v),
            "embellishment" => {
                let tok = v.trim();
                if !tok.is_empty() {
                    it.embellishment = Some(tok.to_string());
                }
            }
            _ => {}
        }
    }
    (it.id != 0).then_some(it)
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
        assert!(parse_item_line("talents=ABC").is_none());
        assert_eq!(parse_item_line("shoulders=,id=5").unwrap().slot, "shoulder");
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
