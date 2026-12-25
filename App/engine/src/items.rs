//! Item names and drop sources from three places, best first: a run's `meta.json`, the
//! character's `candidates.json`, and the Raidbots static dump in `shared/raidbots/`.
use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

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
///
/// Mutable/overlay entries live in `by_id` (checked first); large immutable Raidbots static
/// tables live in a shared sorted `base` slice so cloning and merging across characters is O(1).
#[derive(Clone, Default)]
pub struct ItemDb {
    by_id: HashMap<u32, ItemInfo>,
    base: Option<Arc<Vec<(u32, ItemInfo)>>>,
}

impl ItemDb {
    pub fn get(&self, id: u32) -> Option<&ItemInfo> {
        if let Some(info) = self.by_id.get(&id) {
            return Some(info);
        }
        let base = self.base.as_deref()?;
        let idx = base.binary_search_by_key(&id, |(k, _)| *k).ok()?;
        Some(&base[idx].1)
    }
    pub fn insert(&mut self, id: u32, info: ItemInfo) {
        self.by_id.insert(id, info);
    }
    pub fn len(&self) -> usize {
        match &self.base {
            None => self.by_id.len(),
            Some(base) => {
                base.len()
                    + self
                        .by_id
                        .keys()
                        .filter(|k| base.binary_search_by_key(*k, |(id, _)| *id).is_err())
                        .count()
            }
        }
    }
    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty() && self.base.as_deref().is_none_or(Vec::is_empty)
    }

    /// Adds entries that are not present yet.
    pub fn merge(&mut self, mut other: ItemDb) {
        if self.base.is_none() && other.base.is_some() {
            // Fast path: adopt `other`'s shared immutable base layer without copying or hashing.
            // `self.by_id` stays checked before `self.base`, preserving `self`-wins semantics.
            self.base = other.base.take();
            for (k, v) in other.by_id {
                self.by_id.entry(k).or_insert(v);
            }
            return;
        }
        if self.base.is_none() && other.base.is_none() && other.by_id.len() > self.by_id.len() {
            std::mem::swap(&mut self.by_id, &mut other.by_id);
            for (k, v) in other.by_id {
                self.by_id.insert(k, v);
            }
            return;
        }
        for (k, v) in other.by_id {
            if self.get(k).is_none() {
                self.by_id.insert(k, v);
            }
        }
        if let Some(other_base) = other.base {
            for (k, v) in other_base.iter() {
                if self.get(*k).is_none() {
                    self.by_id.insert(*k, v.clone());
                }
            }
        }
    }

    pub fn from_candidates(path: &Path) -> Result<ItemDb, String> {
        let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        let list: Vec<Candidate> = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        let mut by_id = HashMap::with_capacity(list.len());
        for c in list {
            by_id
                .entry(c.id)
                .or_insert_with(|| from_source_fields(&c.name, &c.source, &c.boss));
        }
        Ok(ItemDb { by_id, base: None })
    }

    pub(crate) fn from_sorted_base(entries: Vec<(u32, ItemInfo)>) -> ItemDb {
        ItemDb {
            by_id: HashMap::new(),
            base: Some(Arc::new(entries)),
        }
    }

    /// Reads `rb_instances.json` and `rb_equippable-items.json` via the unified single-pass
    /// `RaidbotsCatalog` parser. Only active-season sources are labelled; World Bosses and prior
    /// seasons keep their item name without seasonal source tags.
    pub fn from_raidbots(dir: &Path) -> Result<ItemDb, String> {
        crate::raidbots_catalog::RaidbotsCatalog::from_dir(dir).map(|c| c.item_db().clone())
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

    #[test]
    fn raidbots_scanner_handles_unsorted_duplicates_escapes_sources_and_merge() {
        let dir = std::env::temp_dir().join(format!(
            "nem_sim_coach_items_raidbots_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        std::fs::write(
            dir.join("rb_instances.json"),
            r#"[
                {"id": -1, "name": "Mythic+", "type": "dungeon", "encounters": [{"id": 1030, "name": "Temple of Sethraliss"}]},
                {"id": 1030, "name": "Temple of Sethraliss", "type": "dungeon", "encounters": [{"id": 2144, "name": "Galvazzt"}]},
                {"id": 2000, "name": "Nerub-ar Palace", "type": "raid", "encounters": [{"id": 3001, "name": "Queen Ansurek"}]},
                {"id": 3000, "name": "Delves Season 2", "type": "other", "encounters": []}
            ]"#,
        )
        .unwrap();

        // Unsorted IDs, duplicate ID 200 (last wins), escaped quote in name, null vs integer itemSetId.
        std::fs::write(
            dir.join("rb_equippable-items.json"),
            r#"[
                {"id": 300, "name": "Tier \"Helm\"", "itemSetId": 999, "stats": [{"id": 7, "alloc": 100}]},
                {"id": 200, "name": "Old Name", "itemSetId": null},
                {"id": 100, "name": "Dungeon Ring", "sources": [{"instanceId": 1030, "encounterId": 2144}, {"instanceId": -1, "encounterId": 1030}]},
                {"id": 200, "name": "Raid Blade", "sources": [{"instanceId": 2000, "encounterId": 3001}]},
                {"id": 250, "name": "Delve Trinket", "sources": [{"instanceId": 3000, "encounterId": 0}]}
            ]"#,
        )
        .unwrap();

        let rb = ItemDb::from_raidbots(&dir).unwrap();
        assert_eq!(rb.len(), 4);
        assert!(!rb.is_empty());

        let ring = rb.get(100).unwrap();
        assert_eq!(ring.name, "Dungeon Ring");
        assert_eq!(ring.kind, SourceKind::Dungeon);
        assert_eq!(ring.instance.as_deref(), Some("Temple of Sethraliss"));
        assert_eq!(ring.boss.as_deref(), Some("Galvazzt"));

        let blade = rb.get(200).unwrap();
        assert_eq!(blade.name, "Raid Blade");
        assert_eq!(blade.kind, SourceKind::Raid);
        assert_eq!(blade.instance.as_deref(), Some("Nerub-ar Palace"));
        assert_eq!(blade.boss.as_deref(), Some("Queen Ansurek"));

        let delve = rb.get(250).unwrap();
        assert_eq!(delve.kind, SourceKind::Delves);
        assert_eq!(delve.instance.as_deref(), Some("Delves"));

        let tier = rb.get(300).unwrap();
        assert_eq!(tier.name, "Tier \"Helm\"");
        assert_eq!(tier.kind, SourceKind::Tier);

        // Merge precedence: candidates (`self`) override Raidbots (`other`) and len() counts unique IDs.
        let mut cand = ItemDb::default();
        cand.insert(
            200,
            ItemInfo {
                name: "Override Name".into(),
                kind: SourceKind::Owned,
                instance: None,
                boss: None,
            },
        );
        cand.insert(
            999,
            ItemInfo {
                name: "Crafted Only".into(),
                kind: SourceKind::Crafted,
                instance: Some("Crafting".into()),
                boss: None,
            },
        );
        cand.merge(rb.clone());
        assert_eq!(cand.len(), 5);
        assert_eq!(cand.get(200).unwrap().name, "Override Name");
        assert_eq!(cand.get(200).unwrap().kind, SourceKind::Owned);
        assert_eq!(cand.get(100).unwrap().name, "Dungeon Ring");
        assert_eq!(cand.get(999).unwrap().name, "Crafted Only");

        // Malformed equippable-items JSON is rejected cleanly.
        std::fs::write(dir.join("rb_equippable-items.json"), "[{\"id\": 1").unwrap();
        assert!(ItemDb::from_raidbots(&dir).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
