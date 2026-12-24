//! KeystoneLoot v3 import strings: `KeystoneLoot:v3,` + base64(zlib(compact JSON)).
//! Port of `shared/lib/ksl.py`. JSON is `{ "<specId>": [ {itemId, tier, bonusIds, gems?, enchant?} ] }`.
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read, Write};

/// Target priority as KeystoneLoot shows it.
pub const TIER_A: u8 = 2;
pub const TIER_S: u8 = 3;
/// Base item meant for the Catalyst.
pub const TIER_CATALYST: u8 = 5;
/// Bonus id David's strings use for the Myth track.
pub const MYTH_BONUS: u32 = 13440;
pub const CATALYST_BONUS: [u32; 4] = [6652, 13662, 12699, 13440];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KslItem {
    #[serde(rename = "itemId")]
    pub item_id: u32,
    pub tier: u8,
    #[serde(rename = "bonusIds")]
    pub bonus_ids: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gems: Vec<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enchant: Option<u32>,
}

pub type KslList = BTreeMap<String, Vec<KslItem>>;

pub fn encode(list: &KslList) -> Result<String, String> {
    let raw = serde_json::to_vec(list).map_err(|e| e.to_string())?;
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::best());
    enc.write_all(&raw).map_err(|e| e.to_string())?;
    let comp = enc.finish().map_err(|e| e.to_string())?;
    let s = format!("KeystoneLoot:v3,{}", STANDARD.encode(comp));
    if &decode(&s)? != list {
        return Err("round-trip check failed".into());
    }
    Ok(s)
}

/// Maximum decompressed JSON payload size accepted by `decode` (1 MiB) to block zlib bombs.
pub const MAX_KSL_DECOMPRESSED_BYTES: u64 = 1024 * 1024;

pub fn decode(s: &str) -> Result<KslList, String> {
    let s = s.trim();
    let payload = s.split_once(',').map(|(_, p)| p).unwrap_or(s);
    let comp = STANDARD.decode(payload.trim()).map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    ZlibDecoder::new(&comp[..])
        .take(MAX_KSL_DECOMPRESSED_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|e| e.to_string())?;
    if (raw.len() as u64) > MAX_KSL_DECOMPRESSED_BYTES {
        return Err(format!(
            "KeystoneLoot payload exceeded size limit ({MAX_KSL_DECOMPRESSED_BYTES} bytes)"
        ));
    }
    let text = String::from_utf8(raw).map_err(|e| e.to_string())?;
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

/// One spec's list.
pub fn single(spec_id: u32, items: Vec<KslItem>) -> KslList {
    let mut m = BTreeMap::new();
    m.insert(spec_id.to_string(), items);
    m
}

/// All 40 WoW specializations and their Blizzard/SimC spec IDs.
pub const ALL_SPECS: [(&str, u32); 40] = [
    ("Blood Death Knight", 250),
    ("Frost Death Knight", 251),
    ("Unholy Death Knight", 252),
    ("Havoc Demon Hunter", 577),
    ("Vengeance Demon Hunter", 581),
    ("Devourer Demon Hunter", 1480),
    ("Balance Druid", 102),
    ("Feral Druid", 103),
    ("Guardian Druid", 104),
    ("Restoration Druid", 105),
    ("Devastation Evoker", 1467),
    ("Preservation Evoker", 1468),
    ("Augmentation Evoker", 1473),
    ("Beast Mastery Hunter", 253),
    ("Marksmanship Hunter", 254),
    ("Survival Hunter", 255),
    ("Arcane Mage", 62),
    ("Fire Mage", 63),
    ("Frost Mage", 64),
    ("Brewmaster Monk", 268),
    ("Mistweaver Monk", 270),
    ("Windwalker Monk", 269),
    ("Holy Paladin", 65),
    ("Protection Paladin", 66),
    ("Retribution Paladin", 70),
    ("Discipline Priest", 256),
    ("Holy Priest", 257),
    ("Shadow Priest", 258),
    ("Assassination Rogue", 259),
    ("Outlaw Rogue", 260),
    ("Subtlety Rogue", 261),
    ("Elemental Shaman", 262),
    ("Enhancement Shaman", 263),
    ("Restoration Shaman", 264),
    ("Affliction Warlock", 265),
    ("Demonology Warlock", 266),
    ("Destruction Warlock", 267),
    ("Arms Warrior", 71),
    ("Fury Warrior", 72),
    ("Protection Warrior", 73),
];

/// Spec id from SimC's `specialization` text, e.g. "Subtlety Rogue".
pub fn spec_id(spec: &str) -> Option<u32> {
    ALL_SPECS
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(spec.trim()))
        .map(|(_, id)| *id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_real_strings() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../rogue/sub_trickster_nemreaper/ksl_strings.txt"
        );
        // The fixture is personal sim data and is absent from the public mirror.
        let Ok(text) = std::fs::read_to_string(path) else {
            eprintln!("skipped: no fixture at {path}");
            return;
        };
        let mut n = 0;
        for line in text.lines().filter(|l| l.starts_with("KeystoneLoot:")) {
            let list = decode(line).unwrap();
            assert!(list.contains_key("261"));
            let again = encode(&list).unwrap();
            assert_eq!(decode(&again).unwrap(), list);
            n += 1;
        }
        assert!(n >= 4, "expected the K1-K4 strings, got {n}");
    }

    #[test]
    fn spec_ids() {
        assert_eq!(spec_id("Subtlety Rogue"), Some(261));
        assert_eq!(spec_id("Marksmanship Hunter"), Some(254));
        assert_eq!(spec_id("Devourer Demon Hunter"), Some(1480));
        assert_eq!(spec_id("devourer demon hunter"), Some(1480));
        assert_eq!(spec_id("Protection Warrior"), Some(73));

        // All 40 specs resolve cleanly and have unique IDs.
        let mut seen = std::collections::HashSet::new();
        assert_eq!(ALL_SPECS.len(), 40);
        for (name, id) in ALL_SPECS {
            assert_eq!(spec_id(name), Some(id), "missing spec id for {name}");
            assert!(seen.insert(id), "duplicate spec id {id} for {name}");
        }
    }

    #[test]
    fn b1_ksl_decode_rejects_empty_garbage_truncated_and_zlib_bomb() {
        assert!(decode("").is_err());
        assert!(decode("   ").is_err());
        assert!(decode("KeystoneLoot:v3,!!!not-base64!!!").is_err());
        assert!(decode("KeystoneLoot:v3,eJzT").is_err()); // truncated zlib

        // Crafted high-ratio zlib payload: 2 MiB of spaces compresses to ~2 KiB.
        // Without a decompression cap, decode() allocates and parses the entire 2 MiB+.
        let bomb_raw = vec![b' '; 2 * 1024 * 1024];
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::best());
        enc.write_all(&bomb_raw).unwrap();
        let comp = enc.finish().unwrap();
        let bomb = format!("KeystoneLoot:v3,{}", STANDARD.encode(comp));
        let err = decode(&bomb).unwrap_err();
        assert!(
            err.to_ascii_lowercase().contains("limit")
                || err.to_ascii_lowercase().contains("too large"),
            "expected decompression size limit error, got: {err}"
        );
    }
}
