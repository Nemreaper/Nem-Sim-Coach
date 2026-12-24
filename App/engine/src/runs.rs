//! Finds characters and their sim runs on disk.
//!
//! Two layouts are read:
//! - Legacy: `<char>/sims/out/<kind>_<tag>.json`, with optional `<char>/sims/<kind>_meta.json`
//!   and profileset definitions in any `<char>/sims/*.simc`.
//! - Protocol runs: `<char>/Runs/<run>/Out/<tag>.json`, with `<char>/Runs/<run>/meta.json`
//!   and the run's own `.simc` files.
use crate::simc_json::Tag;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Clone, Debug)]
pub struct Run {
    /// Display id: the legacy kind (`scan`) or the run folder name.
    pub id: String,
    /// Folder holding the inputs (`sims/` or the run folder).
    pub dir: PathBuf,
    pub stages: BTreeMap<Tag, PathBuf>,
    pub meta: Option<PathBuf>,
    pub modified: SystemTime,
}

#[derive(Clone, Debug)]
pub struct Character {
    /// `<class>/<char>` folder key, e.g. `rogue/sub_trickster_nemreaper`.
    pub key: String,
    pub dir: PathBuf,
    pub runs: Vec<Run>,
}

impl Character {
    /// Folders to look in for `.simc` profileset definitions and `candidates.json`.
    pub fn sims_dir(&self) -> PathBuf {
        self.dir.join("sims")
    }
}

fn mtime(p: &Path) -> SystemTime {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Splits `scan_5t` into (`scan`, 5T).
pub fn split_stage_name(stem: &str) -> Option<(&str, Tag)> {
    let (kind, tag) = stem.rsplit_once('_')?;
    Some((kind, Tag::parse(tag)?))
}

fn legacy_runs(sims: &Path) -> Vec<Run> {
    let mut by_kind: BTreeMap<String, Run> = BTreeMap::new();
    let Ok(rd) = std::fs::read_dir(sims.join("out")) else {
        return Vec::new();
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("json") {
            continue;
        }
        let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some((kind, tag)) = split_stage_name(stem) else {
            continue;
        };
        let m = mtime(&p);
        let run = by_kind.entry(kind.to_string()).or_insert_with(|| {
            let meta = sims.join(format!("{kind}_meta.json"));
            Run {
                id: kind.to_string(),
                dir: sims.to_path_buf(),
                stages: BTreeMap::new(),
                meta: meta.exists().then_some(meta),
                modified: m,
            }
        });
        run.modified = run.modified.max(m);
        run.stages.insert(tag, p);
    }
    by_kind.into_values().collect()
}

fn protocol_runs(char_dir: &Path) -> Vec<Run> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(char_dir.join("Runs")) else {
        return out;
    };
    for e in rd.flatten() {
        let dir = e.path();
        if !dir.is_dir() {
            continue;
        }
        let mut stages = BTreeMap::new();
        let mut modified = mtime(&dir);
        if let Ok(o) = std::fs::read_dir(dir.join("Out")) {
            for f in o.flatten() {
                let p = f.path();
                if p.extension().and_then(|x| x.to_str()) != Some("json") {
                    continue;
                }
                if let Some(tag) = p.file_stem().and_then(|s| s.to_str()).and_then(Tag::parse) {
                    modified = modified.max(mtime(&p));
                    stages.insert(tag, p);
                }
            }
        }
        let meta = dir.join("meta.json");
        out.push(Run {
            id: e.file_name().to_string_lossy().into_owned(),
            meta: meta.exists().then_some(meta),
            dir,
            stages,
            modified,
        });
    }
    out
}

/// Every character folder under `<root>/<class>/<char>/` that has `sims/out` or `Runs`.
/// Folders whose name starts with `archive` are skipped. Runs are newest first.
pub fn discover(root: &Path) -> Vec<Character> {
    let mut chars = Vec::new();
    let Ok(classes) = std::fs::read_dir(root) else {
        return chars;
    };
    for c in classes.flatten() {
        let class_name = c.file_name().to_string_lossy().into_owned();
        let Ok(inner) = std::fs::read_dir(c.path()) else {
            continue;
        };
        for ch in inner.flatten() {
            let dir = ch.path();
            let folder = ch.file_name().to_string_lossy().into_owned();
            if !dir.is_dir() || folder.to_lowercase().starts_with("archive") {
                continue;
            }
            let mut runs = legacy_runs(&dir.join("sims"));
            runs.extend(protocol_runs(&dir));
            if runs.is_empty() {
                continue;
            }
            runs.sort_by(|a, b| b.modified.cmp(&a.modified).then(a.id.cmp(&b.id)));
            let key = format!("{class_name}/{folder}");
            chars.push(Character { key, dir, runs });
        }
    }
    merge_legacy_beast_aliases(&mut chars);
    chars.sort_by(|a, b| a.key.cmp(&b.key));
    chars
}

/// Backward-compatible alias consolidation for legacy `hunter/beast_<name>` folders created
/// before multi-word spec slugging unified them under `hunter/beast_mastery_<name>`.
/// If only `hunter/beast_<name>` exists on disk, it remains readable as-is; if both exist,
/// runs from `hunter/beast_<name>` are merged into `hunter/beast_mastery_<name>` so the
/// character is never split across two sidebar entries.
fn merge_legacy_beast_aliases(chars: &mut Vec<Character>) {
    let mut canonical_indices: BTreeMap<String, usize> = BTreeMap::new();
    for (idx, ch) in chars.iter().enumerate() {
        canonical_indices.insert(ch.key.clone(), idx);
    }
    let mut merge_into: Vec<(usize, usize)> = Vec::new();
    for (idx, ch) in chars.iter().enumerate() {
        if let Some((class_part, folder)) = ch.key.split_once('/')
            && class_part.eq_ignore_ascii_case("hunter")
            && let Some(rest) = folder.strip_prefix("beast_")
            && !rest.is_empty()
            && !rest.starts_with("mastery_")
        {
            let target_key = format!("{class_part}/beast_mastery_{rest}");
            if let Some(&target_idx) = canonical_indices.get(&target_key) {
                merge_into.push((idx, target_idx));
            }
        }
    }
    if merge_into.is_empty() {
        return;
    }
    let mut removed: Vec<usize> = Vec::with_capacity(merge_into.len());
    for (src_idx, dst_idx) in merge_into {
        let legacy_runs = std::mem::take(&mut chars[src_idx].runs);
        let dst = &mut chars[dst_idx];
        for lrun in legacy_runs {
            if let Some(existing) = dst.runs.iter_mut().find(|r| r.id == lrun.id) {
                for (tag, path) in lrun.stages {
                    existing.stages.entry(tag).or_insert(path);
                }
                if existing.meta.is_none() {
                    existing.meta = lrun.meta;
                }
                existing.modified = existing.modified.max(lrun.modified);
            } else {
                dst.runs.push(lrun);
            }
        }
        dst.runs
            .sort_by(|a, b| b.modified.cmp(&a.modified).then(a.id.cmp(&b.id)));
        removed.push(src_idx);
    }
    removed.sort_unstable_by(|a, b| b.cmp(a));
    for idx in removed {
        chars.remove(idx);
    }
}

/// One `meta.json` entry. Fields follow `scan_meta.json`; `owned` and `ilvl` are new.
#[derive(Clone, Debug, Deserialize)]
pub struct MetaEntry {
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
    pub stats: String,
    #[serde(default)]
    pub owned: bool,
    #[serde(default)]
    pub ilvl: Option<u32>,
}

pub fn read_meta(path: &Path) -> Result<Vec<MetaEntry>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_names() {
        assert_eq!(
            split_stage_name("1206_bags_rt"),
            Some(("1206_bags", Tag::Route))
        );
        assert_eq!(split_stage_name("scan_5t"), Some(("scan", Tag::T5)));
        assert_eq!(split_stage_name("cons_1t_300s"), None);
    }

    #[test]
    fn p1_10_legacy_beast_folder_readable_alone_and_merged_with_beast_mastery() {
        let root = std::env::temp_dir().join(format!(
            "nem_sim_coach_p1_10_beast_alias_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let legacy_out = root
            .join("hunter")
            .join("beast_rexxar")
            .join("sims")
            .join("out");
        std::fs::create_dir_all(&legacy_out).unwrap();
        std::fs::write(legacy_out.join("old_1t.json"), "{}").unwrap();

        // 1. Standalone legacy `hunter/beast_rexxar` remains readable as-is.
        let chars1 = discover(&root);
        assert_eq!(chars1.len(), 1);
        assert_eq!(chars1[0].key, "hunter/beast_rexxar");
        assert_eq!(chars1[0].runs.len(), 1);
        assert_eq!(chars1[0].runs[0].id, "old");

        // 2. Once canonical `hunter/beast_mastery_rexxar` exists, both merge into one character.
        let canon_out = root
            .join("hunter")
            .join("beast_mastery_rexxar")
            .join("sims")
            .join("out");
        std::fs::create_dir_all(&canon_out).unwrap();
        std::fs::write(canon_out.join("new_1t.json"), "{}").unwrap();

        let chars2 = discover(&root);
        assert_eq!(chars2.len(), 1);
        assert_eq!(chars2[0].key, "hunter/beast_mastery_rexxar");
        let run_ids: Vec<&str> = chars2[0].runs.iter().map(|r| r.id.as_str()).collect();
        assert!(run_ids.contains(&"old"));
        assert!(run_ids.contains(&"new"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
