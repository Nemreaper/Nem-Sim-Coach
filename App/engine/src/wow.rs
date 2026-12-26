//! Canonical World of Warcraft metadata: single 13-class / 40-spec table, canonical slot
//! display labels and grouping, and shared 64-bit FNV-1a hashing.

/// WoW class metadata matching SimulationCraft class tokens, Blizzard IDs, armor subclass,
/// and UI display color RGB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WowClass {
    pub token: &'static str,
    pub display: &'static str,
    pub class_id: u32,
    pub armor_subclass: u32, // 1=Cloth, 2=Leather, 3=Mail, 4=Plate
    pub color_rgb: (u8, u8, u8),
}

/// All 13 playable World of Warcraft classes.
pub const WOW_CLASSES: [WowClass; 13] = [
    WowClass {
        token: "deathknight",
        display: "Death Knight",
        class_id: 6,
        armor_subclass: 4,
        color_rgb: (0xE6, 0x52, 0x6A),
    },
    WowClass {
        token: "demonhunter",
        display: "Demon Hunter",
        class_id: 12,
        armor_subclass: 2,
        color_rgb: (0xC7, 0x63, 0xEB),
    },
    WowClass {
        token: "druid",
        display: "Druid",
        class_id: 11,
        armor_subclass: 2,
        color_rgb: (0xFF, 0x8C, 0x2A),
    },
    WowClass {
        token: "evoker",
        display: "Evoker",
        class_id: 13,
        armor_subclass: 3,
        color_rgb: (0x4D, 0xB8, 0x9E),
    },
    WowClass {
        token: "hunter",
        display: "Hunter",
        class_id: 3,
        armor_subclass: 3,
        color_rgb: (0xAA, 0xD3, 0x72),
    },
    WowClass {
        token: "mage",
        display: "Mage",
        class_id: 8,
        armor_subclass: 1,
        color_rgb: (0x52, 0xD0, 0xF0),
    },
    WowClass {
        token: "monk",
        display: "Monk",
        class_id: 10,
        armor_subclass: 2,
        color_rgb: (0x2C, 0xF5, 0xA5),
    },
    WowClass {
        token: "paladin",
        display: "Paladin",
        class_id: 2,
        armor_subclass: 4,
        color_rgb: (0xF4, 0x8C, 0xBA),
    },
    WowClass {
        token: "priest",
        display: "Priest",
        class_id: 5,
        armor_subclass: 1,
        color_rgb: (0xF3, 0xEF, 0xE6),
    },
    WowClass {
        token: "rogue",
        display: "Rogue",
        class_id: 4,
        armor_subclass: 2,
        color_rgb: (0xF5, 0xDC, 0x56),
    },
    WowClass {
        token: "shaman",
        display: "Shaman",
        class_id: 7,
        armor_subclass: 3,
        color_rgb: (0x4B, 0xA3, 0xFF),
    },
    WowClass {
        token: "warlock",
        display: "Warlock",
        class_id: 9,
        armor_subclass: 1,
        color_rgb: (0xA4, 0xA5, 0xF9),
    },
    WowClass {
        token: "warrior",
        display: "Warrior",
        class_id: 1,
        armor_subclass: 4,
        color_rgb: (0xD2, 0xAC, 0x82),
    },
];

/// Canonical metadata for one WoW specialization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WowSpec {
    pub spec_id: u32,
    pub class_token: &'static str,
    pub spec_token: &'static str,
    pub full_display: &'static str,
}

/// All 40 World of Warcraft specializations and their Blizzard/SimC spec IDs.
pub const WOW_SPECS: [WowSpec; 40] = [
    WowSpec {
        spec_id: 250,
        class_token: "deathknight",
        spec_token: "blood",
        full_display: "Blood Death Knight",
    },
    WowSpec {
        spec_id: 251,
        class_token: "deathknight",
        spec_token: "frost",
        full_display: "Frost Death Knight",
    },
    WowSpec {
        spec_id: 252,
        class_token: "deathknight",
        spec_token: "unholy",
        full_display: "Unholy Death Knight",
    },
    WowSpec {
        spec_id: 577,
        class_token: "demonhunter",
        spec_token: "havoc",
        full_display: "Havoc Demon Hunter",
    },
    WowSpec {
        spec_id: 581,
        class_token: "demonhunter",
        spec_token: "vengeance",
        full_display: "Vengeance Demon Hunter",
    },
    WowSpec {
        spec_id: 1480,
        class_token: "demonhunter",
        spec_token: "devourer",
        full_display: "Devourer Demon Hunter",
    },
    WowSpec {
        spec_id: 102,
        class_token: "druid",
        spec_token: "balance",
        full_display: "Balance Druid",
    },
    WowSpec {
        spec_id: 103,
        class_token: "druid",
        spec_token: "feral",
        full_display: "Feral Druid",
    },
    WowSpec {
        spec_id: 104,
        class_token: "druid",
        spec_token: "guardian",
        full_display: "Guardian Druid",
    },
    WowSpec {
        spec_id: 105,
        class_token: "druid",
        spec_token: "restoration",
        full_display: "Restoration Druid",
    },
    WowSpec {
        spec_id: 1467,
        class_token: "evoker",
        spec_token: "devastation",
        full_display: "Devastation Evoker",
    },
    WowSpec {
        spec_id: 1468,
        class_token: "evoker",
        spec_token: "preservation",
        full_display: "Preservation Evoker",
    },
    WowSpec {
        spec_id: 1473,
        class_token: "evoker",
        spec_token: "augmentation",
        full_display: "Augmentation Evoker",
    },
    WowSpec {
        spec_id: 253,
        class_token: "hunter",
        spec_token: "beast_mastery",
        full_display: "Beast Mastery Hunter",
    },
    WowSpec {
        spec_id: 254,
        class_token: "hunter",
        spec_token: "marksmanship",
        full_display: "Marksmanship Hunter",
    },
    WowSpec {
        spec_id: 255,
        class_token: "hunter",
        spec_token: "survival",
        full_display: "Survival Hunter",
    },
    WowSpec {
        spec_id: 62,
        class_token: "mage",
        spec_token: "arcane",
        full_display: "Arcane Mage",
    },
    WowSpec {
        spec_id: 63,
        class_token: "mage",
        spec_token: "fire",
        full_display: "Fire Mage",
    },
    WowSpec {
        spec_id: 64,
        class_token: "mage",
        spec_token: "frost",
        full_display: "Frost Mage",
    },
    WowSpec {
        spec_id: 268,
        class_token: "monk",
        spec_token: "brewmaster",
        full_display: "Brewmaster Monk",
    },
    WowSpec {
        spec_id: 270,
        class_token: "monk",
        spec_token: "mistweaver",
        full_display: "Mistweaver Monk",
    },
    WowSpec {
        spec_id: 269,
        class_token: "monk",
        spec_token: "windwalker",
        full_display: "Windwalker Monk",
    },
    WowSpec {
        spec_id: 65,
        class_token: "paladin",
        spec_token: "holy",
        full_display: "Holy Paladin",
    },
    WowSpec {
        spec_id: 66,
        class_token: "paladin",
        spec_token: "protection",
        full_display: "Protection Paladin",
    },
    WowSpec {
        spec_id: 70,
        class_token: "paladin",
        spec_token: "retribution",
        full_display: "Retribution Paladin",
    },
    WowSpec {
        spec_id: 256,
        class_token: "priest",
        spec_token: "discipline",
        full_display: "Discipline Priest",
    },
    WowSpec {
        spec_id: 257,
        class_token: "priest",
        spec_token: "holy",
        full_display: "Holy Priest",
    },
    WowSpec {
        spec_id: 258,
        class_token: "priest",
        spec_token: "shadow",
        full_display: "Shadow Priest",
    },
    WowSpec {
        spec_id: 259,
        class_token: "rogue",
        spec_token: "assassination",
        full_display: "Assassination Rogue",
    },
    WowSpec {
        spec_id: 260,
        class_token: "rogue",
        spec_token: "outlaw",
        full_display: "Outlaw Rogue",
    },
    WowSpec {
        spec_id: 261,
        class_token: "rogue",
        spec_token: "subtlety",
        full_display: "Subtlety Rogue",
    },
    WowSpec {
        spec_id: 262,
        class_token: "shaman",
        spec_token: "elemental",
        full_display: "Elemental Shaman",
    },
    WowSpec {
        spec_id: 263,
        class_token: "shaman",
        spec_token: "enhancement",
        full_display: "Enhancement Shaman",
    },
    WowSpec {
        spec_id: 264,
        class_token: "shaman",
        spec_token: "restoration",
        full_display: "Restoration Shaman",
    },
    WowSpec {
        spec_id: 265,
        class_token: "warlock",
        spec_token: "affliction",
        full_display: "Affliction Warlock",
    },
    WowSpec {
        spec_id: 266,
        class_token: "warlock",
        spec_token: "demonology",
        full_display: "Demonology Warlock",
    },
    WowSpec {
        spec_id: 267,
        class_token: "warlock",
        spec_token: "destruction",
        full_display: "Destruction Warlock",
    },
    WowSpec {
        spec_id: 71,
        class_token: "warrior",
        spec_token: "arms",
        full_display: "Arms Warrior",
    },
    WowSpec {
        spec_id: 72,
        class_token: "warrior",
        spec_token: "fury",
        full_display: "Fury Warrior",
    },
    WowSpec {
        spec_id: 73,
        class_token: "warrior",
        spec_token: "protection",
        full_display: "Protection Warrior",
    },
];

/// Looks up a WoW class by SimC token or display name (case/space/underscore-insensitive).
pub fn lookup_class(token: &str) -> Option<WowClass> {
    let t = token.trim().to_ascii_lowercase().replace([' ', '_'], "");
    WOW_CLASSES.iter().copied().find(|c| c.token == t)
}

/// Looks up a WoW class by exact display name (e.g. `"Hunter"`, `"Death Knight"`).
pub fn lookup_class_by_display(display: &str) -> Option<WowClass> {
    WOW_CLASSES.iter().copied().find(|c| c.display == display)
}

/// Infers the WoW class from a trailing class name in a SimC specialization string
/// such as `"Subtlety Rogue"` or `"Unholy Death Knight"` (case-insensitive).
/// Multi-word classes (`Death Knight`, `Demon Hunter`) are checked before single-word suffixes.
pub fn class_from_spec_text(spec: &str) -> Option<WowClass> {
    let s = spec.trim().to_ascii_lowercase();
    for c in WOW_CLASSES {
        let disp_low = c.display.to_ascii_lowercase();
        if s.ends_with(&disp_low) || s.ends_with(c.token) {
            return Some(c);
        }
    }
    None
}

/// Strips a trailing class name from a full SimC specialization string (e.g. `"Beast Mastery Hunter"`
/// -> `"beast mastery"`, `"Unholy Death Knight"` -> `"unholy"`).
pub fn strip_class_suffix(spec: &str) -> String {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let low = trimmed.to_ascii_lowercase();
    for c in WOW_CLASSES {
        let disp_low = c.display.to_ascii_lowercase();
        for suffix in [disp_low.as_str(), c.token] {
            if let Some(prefix) = low.strip_suffix(suffix)
                && (prefix.is_empty()
                    || prefix.ends_with(|ch: char| ch.is_whitespace() || ch == '_' || ch == '-'))
            {
                return prefix
                    .trim_end_matches(|ch: char| ch.is_whitespace() || ch == '_' || ch == '-')
                    .trim()
                    .to_string();
            }
        }
    }
    low
}

/// Looks up a WoW spec by its SimC `specialization` display name (e.g. `"Subtlety Rogue"`).
pub fn lookup_spec_by_display(spec: &str) -> Option<WowSpec> {
    let target = spec.trim();
    WOW_SPECS
        .iter()
        .copied()
        .find(|s| s.full_display.eq_ignore_ascii_case(target))
}

/// Looks up a WoW spec by `(class_token, spec_token)`.
pub fn lookup_spec(class_token: &str, spec_token: &str) -> Option<WowSpec> {
    let c = class_token.trim();
    let sp = spec_token.trim();
    WOW_SPECS
        .iter()
        .copied()
        .find(|s| s.class_token.eq_ignore_ascii_case(c) && s.spec_token.eq_ignore_ascii_case(sp))
}

/// Spec ID from SimC's `specialization` text, e.g. `"Subtlety Rogue"` -> `Some(261)`.
pub fn spec_id(spec: &str) -> Option<u32> {
    lookup_spec_by_display(spec).map(|s| s.spec_id)
}

/// Canonical display label for a gear slot or slot group.
/// Maps `"finger"` -> `"Ring"`, `"finger1"` -> `"Ring 1"`, `"finger2"` -> `"Ring 2"`,
/// `"trinket1"` -> `"Trinket 1"`, `"trinket2"` -> `"Trinket 2"`, `"main_hand"` -> `"Main hand"`,
/// `"off_hand"` -> `"Off hand"`, and title-cases all other underscore-separated slot tokens.
pub fn slot_label(slot: &str) -> String {
    match slot {
        "finger" => "Ring".into(),
        "finger1" => "Ring 1".into(),
        "finger2" => "Ring 2".into(),
        "trinket1" => "Trinket 1".into(),
        "trinket2" => "Trinket 2".into(),
        "main_hand" => "Main hand".into(),
        "off_hand" => "Off hand".into(),
        s => s
            .split('_')
            .filter(|w| !w.is_empty())
            .map(|w| {
                let mut c = w.chars();
                c.next()
                    .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// Paired slots (`finger1`/`finger2`, `trinket1`/`trinket2`) share one group key for farm sums
/// and slot filters.
pub fn slot_group(slot: &str) -> &str {
    slot.trim_end_matches(['1', '2'])
}

/// 64-bit FNV-1a offset basis.
pub const FNV1A_64_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
/// 64-bit FNV-1a prime.
pub const FNV1A_64_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Updates a running 64-bit FNV-1a hash with `bytes`.
pub fn fnv1a_64_update(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV1A_64_PRIME);
    }
    h
}

/// Computes the 64-bit FNV-1a hash of `bytes`.
pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    fnv1a_64_update(FNV1A_64_OFFSET, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn canonical_13_classes_and_40_specs_are_complete_and_unique() {
        assert_eq!(WOW_CLASSES.len(), 13);
        assert_eq!(WOW_SPECS.len(), 40);

        let mut class_tokens = HashSet::new();
        let mut class_ids = HashSet::new();
        for c in WOW_CLASSES {
            assert!(
                class_tokens.insert(c.token),
                "duplicate class token {}",
                c.token
            );
            assert!(
                class_ids.insert(c.class_id),
                "duplicate class id {}",
                c.class_id
            );
            assert_eq!(lookup_class(c.token), Some(c));
            assert_eq!(lookup_class(c.display), Some(c));
            assert_eq!(lookup_class_by_display(c.display), Some(c));
        }

        let mut spec_ids = HashSet::new();
        for s in WOW_SPECS {
            assert!(
                spec_ids.insert(s.spec_id),
                "duplicate spec id {}",
                s.spec_id
            );
            assert!(
                lookup_class(s.class_token).is_some(),
                "unknown class token {}",
                s.class_token
            );
            assert_eq!(spec_id(s.full_display), Some(s.spec_id));
            assert_eq!(lookup_spec(s.class_token, s.spec_token), Some(s));
            assert_eq!(
                class_from_spec_text(s.full_display).map(|c| c.token),
                Some(s.class_token)
            );
        }
        assert_eq!(spec_id("Devourer Demon Hunter"), Some(1480));
        assert_eq!(strip_class_suffix("Beast Mastery Hunter"), "beast mastery");
        assert_eq!(strip_class_suffix("Unholy Death Knight"), "unholy");
        assert_eq!(strip_class_suffix("Devourer Demon Hunter"), "devourer");
    }

    #[test]
    fn canonical_slot_labels_align_finger_as_ring() {
        assert_eq!(slot_label("finger"), "Ring");
        assert_eq!(slot_label("finger1"), "Ring 1");
        assert_eq!(slot_label("finger2"), "Ring 2");
        assert_eq!(slot_label("trinket"), "Trinket");
        assert_eq!(slot_label("trinket1"), "Trinket 1");
        assert_eq!(slot_label("main_hand"), "Main hand");
        assert_eq!(slot_label("off_hand"), "Off hand");
        assert_eq!(slot_label("head"), "Head");
        assert_eq!(slot_group("finger1"), "finger");
        assert_eq!(slot_group("finger2"), "finger");
        assert_eq!(slot_group("trinket2"), "trinket");
        assert_eq!(slot_group("head"), "head");
    }

    #[test]
    fn fnv1a_64_matches_standard_test_vectors() {
        assert_eq!(fnv1a_64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a_64(b"foobar"), 0x8594_4171_f739_67e8);
        assert_eq!(
            fnv1a_64_update(fnv1a_64_update(FNV1A_64_OFFSET, b"foo"), b"bar"),
            fnv1a_64(b"foobar")
        );
    }
}
