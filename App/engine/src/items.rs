//! Item names and drop sources from three places, best first: a run's `meta.json`, the
//! character's `candidates.json`, and the Raidbots static dump in `shared/raidbots/`.
use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SourceKind {
    Dungeon,
    Raid,
    Delves,
    Crafted,
    Owned,
    /// Tier set piece: comes from the Catalyst or the raid.
    Tier,
    Other,
}

impl SourceKind {
    pub fn label(self) -> &'static str {
        match self {
            SourceKind::Dungeon => "M+",
            SourceKind::Raid => "Raid",
            SourceKind::Delves => "Delves",
            SourceKind::Crafted => "Crafted",
            SourceKind::Owned => "Owned",
            SourceKind::Tier => "Tier",
            SourceKind::Other => "Other",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ItemInfo {
    pub name: String,
    pub kind: SourceKind,
    /// Where to farm it: a dungeon, a raid, or "Delves".
    pub instance: Option<String>,
    pub boss: Option<String>,
}

/// Maps the `source` and `boss` fields written by `list_candidates.py` and `*_meta.json`.
pub fn from_source_fields(name: &str, source: &str, boss: &str) -> ItemInfo {
    let s = source.trim();
    let b = boss.trim();
    let (kind, instance, boss) = if s == "M+" {
        match b.split_once(" / ") {
            Some((d, e)) => (
                SourceKind::Dungeon,
                Some(d.to_string()),
                Some(e.to_string()),
            ),
            None => (
                SourceKind::Dungeon,
                (!b.is_empty()).then(|| b.to_string()),
                None,
            ),
        }
    } else if s.to_lowercase().starts_with("delve") {
        (SourceKind::Delves, Some("Delves".to_string()), None)
    } else if s.eq_ignore_ascii_case("crafted") {
        (SourceKind::Crafted, Some("Crafting".to_string()), None)
    } else if s.eq_ignore_ascii_case("owned") || s.eq_ignore_ascii_case("bags") {
        (SourceKind::Owned, None, None)
    } else if s.is_empty() {
        (SourceKind::Other, None, None)
    } else {
        let boss = (!b.is_empty() && b != s).then(|| b.to_string());
        (SourceKind::Raid, Some(s.to_string()), boss)
    };
    ItemInfo {
        name: name.to_string(),
        kind,
        instance,
        boss,
    }
}

#[derive(Deserialize)]
struct Candidate {
    id: u32,
    name: String,
    #[serde(default)]
    source: String,
    #[serde(default)]
    boss: String,
}

/// Item lookup by id.
#[derive(Clone, Default)]
pub struct ItemDb {
    by_id: HashMap<u32, ItemInfo>,
}

impl ItemDb {
    pub fn get(&self, id: u32) -> Option<&ItemInfo> {
        self.by_id.get(&id)
    }
    pub fn insert(&mut self, id: u32, info: ItemInfo) {
        self.by_id.insert(id, info);
    }
    pub fn len(&self) -> usize {
        self.by_id.len()
    }
    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }

    /// Adds entries that are not present yet.
    pub fn merge(&mut self, other: ItemDb) {
        for (k, v) in other.by_id {
            self.by_id.entry(k).or_insert(v);
        }
    }

    pub fn from_candidates(path: &Path) -> Result<ItemDb, String> {
        let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        let list: Vec<Candidate> = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        let mut by_id = HashMap::new();
        for c in list {
            by_id
                .entry(c.id)
                .or_insert_with(|| from_source_fields(&c.name, &c.source, &c.boss));
        }
        Ok(ItemDb { by_id })
    }

    /// Reads `rb_instances.json` and `rb_equippable-items.json` (about 50 MB, under a second
    /// in a release build). Only current-season sources are labelled; the rest keep the name.
    pub fn from_raidbots(dir: &Path) -> Result<ItemDb, String> {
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
        struct Src {
            #[serde(rename = "instanceId", default)]
            instance: i64,
            #[serde(rename = "encounterId", default)]
            encounter: i64,
        }
        #[derive(Deserialize)]
        struct Item {
            id: u32,
            name: String,
            #[serde(default)]
            sources: Vec<Src>,
            #[serde(rename = "itemSetId", default)]
            set_id: Option<u32>,
        }
        let inst_bytes = std::fs::read(dir.join("rb_instances.json")).map_err(|e| e.to_string())?;
        let insts: Vec<Inst> = serde_json::from_slice(&inst_bytes).map_err(|e| e.to_string())?;
        let mut inst_kind: HashMap<i64, (String, String)> = HashMap::new();
        let mut enc_name: HashMap<(i64, i64), String> = HashMap::new();
        for i in &insts {
            inst_kind.insert(i.id, (i.name.clone(), i.kind.clone()));
            for e in &i.encounters {
                enc_name.insert((i.id, e.id), e.name.clone());
            }
        }
        let bytes =
            std::fs::read(dir.join("rb_equippable-items.json")).map_err(|e| e.to_string())?;
        let items: Vec<Item> = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let mut by_id = HashMap::with_capacity(items.len());
        for it in items {
            let mut info = ItemInfo {
                name: it.name.clone(),
                kind: if it.set_id.is_some() {
                    SourceKind::Tier
                } else {
                    SourceKind::Other
                },
                instance: None,
                boss: None,
            };
            for s in &it.sources {
                if s.instance == -1 {
                    // Season M+ pool: the encounter id is the dungeon's instance id.
                    let dungeon = enc_name.get(&(-1, s.encounter)).cloned();
                    let boss = it
                        .sources
                        .iter()
                        .find(|x| x.instance == s.encounter)
                        .and_then(|x| enc_name.get(&(x.instance, x.encounter)).cloned());
                    info.kind = SourceKind::Dungeon;
                    info.instance = dungeon;
                    info.boss = boss;
                    break;
                }
                let Some((iname, ikind)) = inst_kind.get(&s.instance) else {
                    continue;
                };
                if ikind.contains("raid") {
                    info.kind = SourceKind::Raid;
                    info.instance = Some(iname.clone());
                    info.boss = enc_name.get(&(s.instance, s.encounter)).cloned();
                    break;
                }
                if iname.to_lowercase().contains("delve") {
                    info.kind = SourceKind::Delves;
                    info.instance = Some("Delves".to_string());
                    break;
                }
            }
            by_id.insert(it.id, info);
        }
        Ok(ItemDb { by_id })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_fields() {
        let i = from_source_fields("Ring", "M+", "Temple of Sethraliss / Galvazzt");
        assert_eq!(i.kind, SourceKind::Dungeon);
        assert_eq!(i.instance.as_deref(), Some("Temple of Sethraliss"));
        assert_eq!(i.boss.as_deref(), Some("Galvazzt"));
        let r = from_source_fields("Tendril", "Kith'ix", "Kith'ix");
        assert_eq!(r.kind, SourceKind::Raid);
        assert_eq!(r.boss, None);
        let d = from_source_fields("Effigy", "Delves S2", "Delves Season 2");
        assert_eq!(d.kind, SourceKind::Delves);
    }
}
