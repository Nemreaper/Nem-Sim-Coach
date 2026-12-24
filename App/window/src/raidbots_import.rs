//! Raidbots report URL (strict SSRF-free HTTPS) and local SimC JSON2 importer.
use crate::engine_mgr::{
    FetchError, HostPolicy, MAX_RAIDBOTS_REPORT_BYTES, build_http_agent, copy, fetch_to_writer,
    is_valid_raidbots_report_id, write_atomic_bytes,
};
use crate::sim_runner::{
    GeneratedMetaEntry, is_valid_talent_string, parse_validated_item_line, safe_slug,
};
use engine::items::ItemDb;
use engine::simc_json::{self, Tag};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

/// Strictly validates a Raidbots report URL and returns `(report_id, canonical_data_json_url)`.
///
/// Accepts ONLY `https://www.raidbots.com/simbot/report/<report_id>` or
/// `https://raidbots.com/simbot/report/<report_id>` (optional single trailing `/`),
/// where `<report_id>` is strictly ASCII alphanumeric (`10..=64` chars).
pub fn parse_raidbots_report_url(raw: &str) -> Result<(String, String), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|c| c.is_control())
        || trimmed.contains("..")
        || trimmed.contains('\\')
    {
        return Err(copy::ERR_INVALID_RAIDBOTS_URL.into());
    }
    let url = Url::parse(trimmed).map_err(|_| copy::ERR_INVALID_RAIDBOTS_URL.to_string())?;
    if url.scheme() != "https" {
        return Err(copy::ERR_INVALID_RAIDBOTS_URL.into());
    }
    if !url.username().is_empty() || url.password().is_some() || url.port().is_some() {
        return Err(copy::ERR_INVALID_RAIDBOTS_URL.into());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(copy::ERR_INVALID_RAIDBOTS_URL.into());
    }
    let host = url
        .host_str()
        .ok_or_else(|| copy::ERR_INVALID_RAIDBOTS_URL.to_string())?
        .to_ascii_lowercase();
    if host != "www.raidbots.com" && host != "raidbots.com" {
        return Err(copy::ERR_INVALID_RAIDBOTS_URL.into());
    }
    let path = url.path();
    if path.contains('\\') || path.contains("..") {
        return Err(copy::ERR_INVALID_RAIDBOTS_URL.into());
    }
    let stripped = path.strip_suffix('/').unwrap_or(path);
    let Some(report_id) = stripped.strip_prefix("/simbot/report/") else {
        return Err(copy::ERR_INVALID_RAIDBOTS_URL.into());
    };
    if !is_valid_raidbots_report_id(report_id) {
        return Err(copy::ERR_INVALID_RAIDBOTS_URL.into());
    }
    let data_url = format!("https://www.raidbots.com/simbot/report/{report_id}/data.json");
    Ok((report_id.to_string(), data_url))
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Deterministic, case-collision-safe run ID for a Raidbots report ID.
/// Two report IDs that differ only in ASCII case produce distinct lowercase filenames on
/// Windows/macOS filesystems.
pub fn raidbots_run_id(report_id: &str) -> String {
    let hash = fnv1a_64(report_id.as_bytes());
    let low = report_id.to_ascii_lowercase();
    let prefix = &low[..low.len().min(40)];
    let hash48 = hash & 0x0000_ffff_ffff_ffff;
    format!("rb_{prefix}_{hash48:012x}")
}

/// Deterministic, case-, punctuation-, and folder-collision-safe run ID derived from a local
/// file's base stem and canonical parent directory.
/// - Sibling multi-stage files in the SAME directory (`scan_1t.json` and `scan_5t.json`) share
///   the exact same run ID so multi-stage local imports group together cleanly.
/// - Same-basename files from DIFFERENT directories (`dir_a/report.json` vs `dir_b/report.json`)
///   produce distinct run IDs so unrelated imports never overwrite each other.
pub fn local_import_run_id(base_stem: &str, parent_dir: Option<&Path>) -> Option<String> {
    let slug = safe_slug(base_stem).ok()?;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    if let Some(dir) = parent_dir.filter(|p| !p.as_os_str().is_empty()) {
        let resolved = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        for &b in resolved.to_string_lossy().as_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        // Domain separator between parent directory path and file stem.
        h ^= 0xff;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    for &b in base_stem.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let hash48 = h & 0x0000_ffff_ffff_ffff;
    let prefix = &slug[..slug.len().min(48)];
    Some(format!("{prefix}_{hash48:012x}"))
}

static IMPORT_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug)]
pub struct ImportSuccess {
    pub char_key: String,
    pub run_id: String,
    pub player: String,
    pub tag: Tag,
}

#[derive(Clone, Debug)]
pub enum ImportMsg {
    Done(ImportSuccess),
    Failed {
        message: String,
        details: String,
        is_local: bool,
    },
    Cancelled,
}

pub struct ImportJobHandle {
    pub rx: Receiver<ImportMsg>,
    cancel: Arc<AtomicBool>,
}

impl ImportJobHandle {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn from_rx_for_test(rx: Receiver<ImportMsg>) -> (Self, Arc<AtomicBool>) {
        let cancel = Arc::new(AtomicBool::new(false));
        (
            Self {
                rx,
                cancel: cancel.clone(),
            },
            cancel,
        )
    }
}

/// Maps a Raidbots `FetchError` to a clear, cause-specific user-facing message.
pub fn raidbots_fetch_error_message(err: &FetchError) -> &'static str {
    match err {
        FetchError::Transport(_) => {
            "Could not reach Raidbots (offline or timed out). Check your internet connection and try again."
        }
        FetchError::HttpStatus(429, _) => {
            "Raidbots rate-limited this request (HTTP 429). Wait a moment and try again."
        }
        FetchError::HttpStatus(403 | 404, _) => {
            "That Raidbots report was not found or is private (HTTP 403/404). Make sure the link is public and still exists."
        }
        FetchError::HttpStatus(500..=599, _) => {
            "Raidbots returned a server error (5xx). Wait a moment and try again."
        }
        FetchError::TooLarge(_) => {
            "That Raidbots report exceeded the 50 MB size limit."
        }
        _ => copy::ERR_INVALID_RAIDBOTS_URL,
    }
}

impl Drop for ImportJobHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Starts a background HTTPS fetch + import for a public Raidbots report URL.
pub fn start_raidbots_url_import(
    raw_url: String,
    root: PathBuf,
    ctx: eframe::egui::Context,
) -> ImportJobHandle {
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    std::thread::spawn(move || {
        let (report_id, data_url) = match parse_raidbots_report_url(&raw_url) {
            Ok(v) => v,
            Err(e) => {
                let _ = tx.send(ImportMsg::Failed {
                    message: e,
                    details: format!("Rejected Raidbots report URL: {raw_url}"),
                    is_local: false,
                });
                ctx.request_repaint();
                return;
            }
        };
        let agent = build_http_agent();
        let mut bytes = Vec::new();
        match fetch_to_writer(
            &agent,
            &data_url,
            HostPolicy::RaidbotsReport(&report_id),
            MAX_RAIDBOTS_REPORT_BYTES,
            &c,
            &mut bytes,
            |_, _| {},
        ) {
            Ok(_) => {}
            Err(FetchError::Cancelled) => {
                let _ = tx.send(ImportMsg::Cancelled);
                ctx.request_repaint();
                return;
            }
            Err(e) => {
                let _ = tx.send(ImportMsg::Failed {
                    message: raidbots_fetch_error_message(&e).into(),
                    details: format!("Fetch {data_url} failed: {e}"),
                    is_local: false,
                });
                ctx.request_repaint();
                return;
            }
        }
        let run_id = raidbots_run_id(&report_id);
        match import_json_bytes(&bytes, &root, Some(&run_id)) {
            Ok(res) => {
                let _ = tx.send(ImportMsg::Done(res));
            }
            Err(e) => {
                let _ = tx.send(ImportMsg::Failed {
                    message: copy::ERR_INVALID_RAIDBOTS_URL.into(),
                    details: e,
                    is_local: false,
                });
            }
        }
        ctx.request_repaint();
    });
    ImportJobHandle { rx, cancel }
}

/// Starts a background local JSON file import so file reading, JSON parsing, and disk writes
/// never block the egui UI thread.
pub fn start_local_json_import(
    path: PathBuf,
    root: PathBuf,
    ctx: eframe::egui::Context,
) -> ImportJobHandle {
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    std::thread::spawn(move || {
        if c.load(Ordering::Relaxed) {
            let _ = tx.send(ImportMsg::Cancelled);
            ctx.request_repaint();
            return;
        }
        match import_local_json(&path, &root) {
            Ok(res) => {
                if c.load(Ordering::Relaxed) {
                    let _ = tx.send(ImportMsg::Cancelled);
                } else {
                    let _ = tx.send(ImportMsg::Done(res));
                }
            }
            Err((message, details)) => {
                if c.load(Ordering::Relaxed) {
                    let _ = tx.send(ImportMsg::Cancelled);
                } else {
                    let _ = tx.send(ImportMsg::Failed {
                        message,
                        details,
                        is_local: true,
                    });
                }
            }
        }
        ctx.request_repaint();
    });
    ImportJobHandle { rx, cancel }
}

/// Reads at most `max_bytes` from `path` using a bounded streaming reader (`take(max_bytes + 1)`),
/// preventing TOCTOU races or unbounded reads on special files.
pub fn read_bounded_file(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    let file = fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut limited = file.take(max_bytes.saturating_add(1));
    let mut bytes = Vec::new();
    limited
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    if (bytes.len() as u64) > max_bytes {
        return Err(format!("file exceeded size limit ({max_bytes} bytes)"));
    }
    Ok(bytes)
}

/// Imports a local SimC `json2` or Raidbots `data.json` file into `<root>/<class>/<char>/sims/out/`.
pub fn import_local_json(path: &Path, root: &Path) -> Result<ImportSuccess, (String, String)> {
    let bytes = read_bounded_file(path, MAX_RAIDBOTS_REPORT_BYTES)
        .map_err(|e| (copy::ERR_INVALID_LOCAL_JSON.into(), e))?;
    let stem_hint = path
        .file_stem()
        .and_then(|s| s.to_str())
        .and_then(|s| {
            // Strip trailing `_1t`, `_5t`, etc. if present so multi-stage runs group cleanly.
            let base = engine::runs::split_stage_name(s)
                .map(|(k, _)| k)
                .unwrap_or(s);
            local_import_run_id(base, path.parent())
        });
    import_json_bytes(&bytes, root, stem_hint.as_deref())
        .map_err(|e| (copy::ERR_INVALID_LOCAL_JSON.into(), e))
}

/// Regenerates ONLY safe `profileset."<name>"+=...` definitions (validated gear items and talent
/// strings) from untrusted Raidbots `simbot.input` text — never persists arbitrary raw directives.
pub fn sanitize_imported_profilesets(raw_input: &str) -> Option<String> {
    let defs = engine::simc_input::parse_profilesets(raw_input);
    let mut out = String::new();
    for def in defs {
        let safe_name: String = def
            .name
            .chars()
            .filter(|c| !c.is_control() && *c != '"' && *c != '\\' && *c != '$')
            .take(128)
            .collect();
        if safe_name.is_empty() {
            continue;
        }
        let mut lines = Vec::new();
        for item in &def.items {
            let line = format!("{}={}", item.slot, item.raw);
            if let Some(validated) = parse_validated_item_line(&line) {
                lines.push(format!(
                    "profileset.\"{safe_name}\"+={}\n",
                    validated.to_simc_line()
                ));
            }
        }
        if let Some(tal) = &def.talents
            && is_valid_talent_string(tal)
        {
            lines.push(format!("profileset.\"{safe_name}\"+=talents={tal}\n"));
        }
        if !lines.is_empty() {
            if let Some(lbl) = &def.label {
                let safe_lbl: String = lbl
                    .chars()
                    .filter(|c| !c.is_control() && *c != '\n' && *c != '\r')
                    .take(80)
                    .collect();
                if !safe_lbl.is_empty() {
                    out.push_str(&format!("# {safe_lbl}\n"));
                }
            }
            for l in lines {
                out.push_str(&l);
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

/// Validates and writes SimC `json2` or Raidbots `data.json` bytes into canonical storage.
pub fn import_json_bytes(
    bytes: &[u8],
    root: &Path,
    run_id_hint: Option<&str>,
) -> Result<ImportSuccess, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("JSON is not UTF-8: {e}"))?;
    let stage = simc_json::parse_stage(text)?;
    let raw_val: Value = serde_json::from_str(text).map_err(|e| format!("parse JSON value: {e}"))?;

    // Extract optional Raidbots `simbot` metadata if present.
    let simbot = raw_val.get("simbot");
    let simbot_fight_style = simbot
        .and_then(|s| s.pointer("/meta/rawFormData/fightStyle"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let fight_style = if !stage.fight_style.is_empty() {
        stage.fight_style.as_str()
    } else {
        simbot_fight_style
    };
    let tag = simc_json::infer_tag(fight_style, stage.targets);

    let class_raw = simbot
        .and_then(|s| s.get("charClass"))
        .and_then(Value::as_str)
        .map(|s| s.to_ascii_lowercase().replace(' ', ""))
        .filter(|s| !s.is_empty())
        .or_else(|| simc_json::infer_class_slug(&stage.spec).map(str::to_string))
        .unwrap_or_else(|| "imported".to_string());
    let class_slug = safe_slug(&class_raw).unwrap_or_else(|_| "imported".to_string());

    let player = if !stage.player.trim().is_empty() {
        stage.player.trim().to_string()
    } else {
        simbot
            .and_then(|s| s.get("player"))
            .and_then(Value::as_str)
            .unwrap_or("Character")
            .to_string()
    };
    let spec_part = stage
        .spec
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let char_raw = if spec_part.is_empty() {
        player.clone()
    } else {
        format!("{spec_part}_{player}")
    };
    let char_slug = safe_slug(&char_raw).unwrap_or_else(|_| "character".to_string());

    let run_id = match run_id_hint.and_then(|h| safe_slug(h).ok()) {
        Some(h) => h,
        None => {
            let millis = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let seq = IMPORT_SEQ.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            format!("import_{millis}_{pid:x}_{seq:x}")
        }
    };

    let sims_dir = root.join(&class_slug).join(&char_slug).join("sims");
    let out_dir = sims_dir.join("out");
    fs::create_dir_all(&out_dir).map_err(|e| format!("create output dir: {e}"))?;

    // If Raidbots `simbot.input` carries profileset definitions, regenerate ONLY validated
    // gear/talent profilesets into `<run_id>.simc` so untrusted directives are never persisted.
    let mut profileset_slots: HashMap<String, String> = HashMap::new();
    if let Some(input_str) = simbot.and_then(|s| s.get("input")).and_then(Value::as_str)
        && input_str.contains("profileset.")
        && let Some(clean_ps) = sanitize_imported_profilesets(input_str)
    {
        for def in engine::simc_input::parse_profilesets(&clean_ps) {
            if def.items.len() == 1 {
                profileset_slots.insert(def.name, def.items[0].slot.clone());
            }
        }
        write_atomic_bytes(&sims_dir.join(format!("{run_id}.simc")), clean_ps.as_bytes())
            .map_err(|e| format!("write imported .simc: {e}"))?;
    }

    // Whenever profileset names use Raidbots Droptimizer `/` encoding
    // (`instance/difficulty/encounter/itemId/ilvl/...`), synthesize `<run_id>_meta.json` using
    // Raidbots static data if installed so Overview / Upgrades / Farm Targets resolve cleanly
    // even when `simbot.input` was also present, while preserving known slot definitions.
    if !stage.sets.is_empty() {
        let rb_dir = root.join("shared").join("raidbots");
        let db = ItemDb::from_raidbots(&rb_dir).ok();
        let meta_entries = synthesize_raidbots_meta(&stage.sets, db.as_ref(), &profileset_slots);
        if !meta_entries.is_empty()
            && let Ok(meta_bytes) = serde_json::to_vec_pretty(&meta_entries)
        {
            write_atomic_bytes(&sims_dir.join(format!("{run_id}_meta.json")), &meta_bytes)
                .map_err(|e| format!("write imported _meta.json: {e}"))?;
        }
    }

    let json_dst = out_dir.join(format!("{run_id}_{}.json", tag.code()));
    write_atomic_bytes(&json_dst, bytes)?;

    Ok(ImportSuccess {
        char_key: format!("{class_slug}/{char_slug}"),
        run_id,
        player,
        tag,
    })
}

/// Attempts to decode Raidbots Droptimizer profileset names (`inst/diff/enc/itemId/ilvl/...`)
/// into `MetaEntry` records so item names & drop sources populate automatically, preserving any
/// known slot from sanitized profilesets or JSON overrides.
fn synthesize_raidbots_meta(
    sets: &[simc_json::SetResult],
    db: Option<&ItemDb>,
    profileset_slots: &HashMap<String, String>,
) -> Vec<GeneratedMetaEntry> {
    let mut out = Vec::new();
    for s in sets {
        let parts: Vec<&str> = s.name.split('/').collect();
        if parts.len() < 4 {
            continue;
        }
        if parts[0].parse::<i64>().is_err() || parts[2].parse::<i64>().is_err() {
            continue;
        }
        let Ok(item_id) = parts[3].parse::<u32>() else {
            continue;
        };
        if item_id == 0 {
            continue;
        }
        let ilvl = parts
            .get(4)
            .and_then(|x| x.parse::<u32>().ok())
            .filter(|&l| (100..=1000).contains(&l));
        let slot = profileset_slots
            .get(&s.name)
            .cloned()
            .or_else(|| {
                s.overrides
                    .as_ref()
                    .and_then(|o| (o.gear.len() == 1).then(|| o.gear[0].slot.clone()))
            })
            .unwrap_or_default();
        let (item_name, source, boss) = if let Some(info) = db.and_then(|d| d.get(item_id)) {
            let src = match info.kind {
                engine::items::SourceKind::Dungeon => "M+".to_string(),
                engine::items::SourceKind::Delves => "Delves".to_string(),
                engine::items::SourceKind::Raid => {
                    info.instance.clone().unwrap_or_else(|| "Raid".into())
                }
                _ => info.instance.clone().unwrap_or_default(),
            };
            let b = match info.kind {
                engine::items::SourceKind::Dungeon => match (&info.instance, &info.boss) {
                    (Some(i), Some(b)) => format!("{i} / {b}"),
                    (Some(i), None) => i.clone(),
                    _ => String::new(),
                },
                _ => info.boss.clone().unwrap_or_default(),
            };
            (info.name.clone(), src, b)
        } else {
            (format!("Item {item_id}"), String::new(), String::new())
        };
        out.push(GeneratedMetaEntry {
            name: s.name.clone(),
            slot,
            kind: "drop".into(),
            id: item_id,
            item: item_name,
            source,
            boss,
            owned: false,
            ilvl,
        });
    }
    out
}

/// Opens `https://www.raidbots.com/simbot` in the user's default browser (hardcoded safe URL).
pub fn open_raidbots_in_browser() -> Result<(), String> {
    const URL: &str = "https://www.raidbots.com/simbot";
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("cmd")
            .args(["/C", "start", "", URL])
            .creation_flags(crate::engine_mgr::CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(URL)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(URL)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine::items::ItemDb;
    use engine::rank::{self, Context, Focus, Inputs};
    use engine::runs;

    #[test]
    fn raidbots_url_parser_blocks_ssrf_and_accepts_valid_reports() {
        // Valid URLs
        let (id1, u1) =
            parse_raidbots_report_url("https://www.raidbots.com/simbot/report/aBcDe123456789")
                .unwrap();
        assert_eq!(id1, "aBcDe123456789");
        assert_eq!(
            u1,
            "https://www.raidbots.com/simbot/report/aBcDe123456789/data.json"
        );

        let (id2, u2) =
            parse_raidbots_report_url("https://raidbots.com/simbot/report/9876543210XYZ/")
                .unwrap();
        assert_eq!(id2, "9876543210XYZ");
        assert_eq!(
            u2,
            "https://www.raidbots.com/simbot/report/9876543210XYZ/data.json"
        );

        // Reject HTTP, wrong hosts, IP literals, userinfo, port, query, fragment, traversal, bad IDs
        let bad = [
            "http://www.raidbots.com/simbot/report/aBcDe123456789",
            "https://evil.com/simbot/report/aBcDe123456789",
            "https://www.raidbots.com.evil.com/simbot/report/aBcDe123456789",
            "https://127.0.0.1/simbot/report/aBcDe123456789",
            "https://user@www.raidbots.com/simbot/report/aBcDe123456789",
            "https://www.raidbots.com:444/simbot/report/aBcDe123456789",
            "https://www.raidbots.com/simbot/report/aBcDe123456789?x=1",
            "https://www.raidbots.com/simbot/report/aBcDe123456789#frag",
            "https://www.raidbots.com/simbot/report/../../etc/passwd",
            "https://www.raidbots.com/simbot/report/short",
            "https://www.raidbots.com/simbot/report/bad_chars!12345",
            "https://www.raidbots.com/simbot/report/aBcDe123456789/extra",
            "file:///etc/passwd",
            "",
        ];
        for b in bad {
            assert_eq!(
                parse_raidbots_report_url(b).unwrap_err(),
                copy::ERR_INVALID_RAIDBOTS_URL,
                "expected rejection for {b}"
            );
        }
    }

    #[test]
    fn imports_raidbots_and_local_json_end_to_end_into_engine() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_import_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let sample_rb = r#"{
            "version": "1210-01",
            "simbot": {
                "charClass": "rogue",
                "player": "Nemreaper",
                "input": "profileset.\"bag_neck_Pendant\"+=neck=,id=251142,ilevel=341\n"
            },
            "sim": {
                "options": { "fight_style": "DungeonSlice", "desired_targets": 1 },
                "players": [{
                    "name": "Nemreaper",
                    "specialization": "Subtlety Rogue",
                    "collected_data": { "dps": { "mean": 100000.0, "mean_std_dev": 100.0 } },
                    "gear": { "neck": { "name": "old_neck", "encoded_item": "old,id=100", "ilevel": 320 } }
                }],
                "profilesets": {
                    "results": [
                        { "name": "bag_neck_Pendant", "mean": 103000.0, "stddev": 400.0, "iterations": 1000 }
                    ]
                }
            }
        }"#;

        let res = import_json_bytes(sample_rb.as_bytes(), &base, Some("rb_abc1234567")).unwrap();
        assert_eq!(res.tag, Tag::Slice);
        assert_eq!(res.player, "Nemreaper");
        assert_eq!(res.run_id, "rb_abc1234567");

        // Verify engine discovers and ranks the imported run end-to-end!
        let chars = runs::discover(&base);
        assert_eq!(chars.len(), 1);
        assert_eq!(chars[0].key, res.char_key);
        let run = &chars[0].runs[0];
        assert!(run.stages.contains_key(&Tag::Slice));
        let db = ItemDb::default();
        let inputs = Inputs::load(&run.dir);
        let rep = rank::build(run, &Context { db: &db, inputs: &inputs }, Focus::MPlus);
        assert_eq!(rep.player, "Nemreaper");
        assert_eq!(rep.rows.len(), 1);
        assert!(rep.rows[0].real_gain());
        assert!((rep.rows[0].score.unwrap().pct - 3.0).abs() < 0.01);

        // Invalid local JSON returns exact Publisher error string.
        let bad_file = base.join("broken.json");
        fs::write(&bad_file, "{ not valid simc json").unwrap();
        let (msg, _) = import_local_json(&bad_file, &base).unwrap_err();
        assert_eq!(msg, copy::ERR_INVALID_LOCAL_JSON);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn synthesizes_droptimizer_meta_for_encoded_raidbots_names() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_rb_drop_meta_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let rb_dir = base.join("shared").join("raidbots");
        fs::create_dir_all(&rb_dir).unwrap();
        fs::write(
            rb_dir.join("rb_instances.json"),
            r#"[{"id":-1,"name":"M+","type":"dungeon","encounters":[{"id":1030,"name":"Temple"}]},{"id":1030,"name":"Temple","type":"dungeon","encounters":[{"id":2144,"name":"Galvazzt"}]}]"#,
        )
        .unwrap();
        fs::write(
            rb_dir.join("rb_equippable-items.json"),
            r#"[{"id":158366,"name":"Charged Sandstone Band","sources":[{"instanceId":1030,"encounterId":2144},{"instanceId":-1,"encounterId":1030}]}]"#,
        )
        .unwrap();

        let dropt_json = r#"{
            "version": "1210-01",
            "simbot": { "charClass": "hunter", "player": "Nemranger" },
            "sim": {
                "options": { "fight_style": "Patchwerk", "desired_targets": 1 },
                "players": [{
                    "name": "Nemranger",
                    "specialization": "Marksmanship Hunter",
                    "collected_data": { "dps": { "mean": 150000.0, "mean_std_dev": 100.0 } }
                }],
                "profilesets": {
                    "results": [
                        { "name": "1030/mythic-plus/2144/158366/334", "mean": 155000.0, "stddev": 300.0, "iterations": 1000 }
                    ]
                }
            }
        }"#;
        let res = import_json_bytes(dropt_json.as_bytes(), &base, Some("rb_dropt12345")).unwrap();
        assert_eq!(res.tag, Tag::T1);
        let chars = runs::discover(&base);
        assert_eq!(chars.len(), 1);
        let run = &chars[0].runs[0];
        assert!(run.meta.is_some());
        let db = ItemDb::from_raidbots(&rb_dir).unwrap();
        let inputs = Inputs::load(&run.dir);
        let rep = rank::build(run, &Context { db: &db, inputs: &inputs }, Focus::Raid);
        assert_eq!(rep.rows[0].title, "Charged Sandstone Band");
        let farms = rank::farm_sources(&rep);
        assert_eq!(farms.len(), 1);
        assert_eq!(farms[0].name, "Temple");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn bounded_streaming_reader_rejects_oversize_files() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_bounded_read_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let exact = base.join("exact.json");
        fs::write(&exact, vec![b'a'; 64]).unwrap();
        assert_eq!(read_bounded_file(&exact, 64).unwrap().len(), 64);

        let over = base.join("over.json");
        fs::write(&over, vec![b'a'; 65]).unwrap();
        let err = read_bounded_file(&over, 64).unwrap_err();
        assert!(err.contains("size limit"), "unexpected error: {err}");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn case_colliding_raidbots_report_ids_produce_distinct_filenames() {
        let id_a = raidbots_run_id("aBcDe1234567");
        let id_b = raidbots_run_id("AbCdE1234567");
        assert_ne!(id_a, id_b);
        assert_ne!(id_a.to_ascii_lowercase(), id_b.to_ascii_lowercase());
        assert!(safe_slug(&id_a).is_ok());
        assert!(safe_slug(&id_b).is_ok());
        // Deterministic for identical case
        assert_eq!(id_a, raidbots_run_id("aBcDe1234567"));

        // Local stem IDs group same base stem across stages, while separating case variants
        let dir = Path::new("/tmp/sim_folder_a");
        let stem_a = local_import_run_id("MyScan", Some(dir)).unwrap();
        let stem_b = local_import_run_id("myscan", Some(dir)).unwrap();
        assert_ne!(stem_a, stem_b);
        assert_eq!(stem_a, local_import_run_id("MyScan", Some(dir)).unwrap());
    }

    #[test]
    fn local_imports_separate_same_basename_across_folders_and_group_multistage_siblings() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_folder_collision_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("workspace");
        let dir_a = base.join("folder_a");
        let dir_b = base.join("folder_b");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();

        let make_json = |targets: u32, dps: f64| {
            format!(
                r#"{{
                    "version": "1210-01",
                    "simbot": {{ "charClass": "rogue", "player": "Nemreaper" }},
                    "sim": {{
                        "options": {{ "fight_style": "Patchwerk", "desired_targets": {targets} }},
                        "players": [{{
                            "name": "Nemreaper",
                            "specialization": "Subtlety Rogue",
                            "collected_data": {{ "dps": {{ "mean": {dps}, "mean_std_dev": 50.0 }} }}
                        }}],
                        "profilesets": {{ "results": [] }}
                    }}
                }}"#
            )
        };

        // 1. Two unrelated `report.json` files from different directories must NOT collide.
        let rep_a = dir_a.join("report.json");
        let rep_b = dir_b.join("report.json");
        fs::write(&rep_a, make_json(1, 100000.0)).unwrap();
        fs::write(&rep_b, make_json(1, 110000.0)).unwrap();

        let res_a = import_local_json(&rep_a, &root).unwrap();
        let res_b = import_local_json(&rep_b, &root).unwrap();
        assert_ne!(
            res_a.run_id, res_b.run_id,
            "same-basename local JSONs from different folders must produce distinct run IDs"
        );

        // 2. Multi-stage sibling files in the SAME directory must share one run ID and group cleanly.
        let scan_1t = dir_a.join("scan_1t.json");
        let scan_5t = dir_a.join("scan_5t.json");
        fs::write(&scan_1t, make_json(1, 102000.0)).unwrap();
        fs::write(&scan_5t, make_json(5, 350000.0)).unwrap();

        let res_1t = import_local_json(&scan_1t, &root).unwrap();
        let res_5t = import_local_json(&scan_5t, &root).unwrap();
        assert_eq!(res_1t.run_id, res_5t.run_id);
        assert_eq!(res_1t.tag, Tag::T1);
        assert_eq!(res_5t.tag, Tag::T5);

        let chars = runs::discover(&root);
        assert_eq!(chars.len(), 1);
        assert_eq!(chars[0].runs.len(), 3);
        let grouped = chars[0]
            .runs
            .iter()
            .find(|r| r.id == res_1t.run_id)
            .expect("grouped multi-stage run present");
        assert!(grouped.stages.contains_key(&Tag::T1));
        assert!(grouped.stages.contains_key(&Tag::T5));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn imported_simbot_input_strips_unsafe_directives() {
        let dirty = "input=evil.simc\n\
reforge_plot_output_file=bad.csv\n\
$(shell_expand)\n\
profileset.\"bag_head\"+=head=,id=271510,ilevel=334\n\
profileset.\"tal_aoe\"+=talents=CUQA5HmDzx68KWyrW\n\
profileset.\"bad_io\"+=json2=/etc/passwd\n";
        let clean = sanitize_imported_profilesets(dirty).unwrap();
        assert!(clean.contains("profileset.\"bag_head\"+=head=,id=271510,ilevel=334"));
        assert!(clean.contains("profileset.\"tal_aoe\"+=talents=CUQA5HmDzx68KWyrW"));
        assert!(!clean.contains("input="));
        assert!(!clean.contains("reforge_plot_output_file"));
        assert!(!clean.contains("$("));
        assert!(!clean.contains("json2="));
    }

    #[test]
    fn s10_raidbots_fetch_errors_map_to_distinct_messages() {
        let cases = [
            (
                FetchError::Transport("connection timed out".into()),
                "offline or timed out",
            ),
            (
                FetchError::Transport("dns lookup failed".into()),
                "offline or timed out",
            ),
            (
                FetchError::HttpStatus(429, "https://www.raidbots.com/simbot/report/x/data.json".into()),
                "rate-limited",
            ),
            (
                FetchError::HttpStatus(403, "https://www.raidbots.com/simbot/report/x/data.json".into()),
                "not found or is private",
            ),
            (
                FetchError::HttpStatus(404, "https://www.raidbots.com/simbot/report/x/data.json".into()),
                "not found or is private",
            ),
            (
                FetchError::HttpStatus(500, "https://www.raidbots.com/simbot/report/x/data.json".into()),
                "server error",
            ),
            (
                FetchError::HttpStatus(503, "https://www.raidbots.com/simbot/report/x/data.json".into()),
                "server error",
            ),
            (
                FetchError::Policy("blocked".into()),
                copy::ERR_INVALID_RAIDBOTS_URL,
            ),
        ];
        for (err, expected_substr) in cases {
            let msg = raidbots_fetch_error_message(&err);
            assert!(
                msg.contains(expected_substr),
                "for {err:?}, expected message containing '{expected_substr}', got: '{msg}'"
            );
        }
        // Distinct categories must not reuse the generic bad-link message.
        let offline = raidbots_fetch_error_message(&FetchError::Transport("offline".into()));
        let rate = raidbots_fetch_error_message(&FetchError::HttpStatus(429, String::new()));
        let not_found = raidbots_fetch_error_message(&FetchError::HttpStatus(404, String::new()));
        let server = raidbots_fetch_error_message(&FetchError::HttpStatus(502, String::new()));
        let uniq: std::collections::HashSet<&str> = [
            offline,
            rate,
            not_found,
            server,
            copy::ERR_INVALID_RAIDBOTS_URL,
        ]
        .into_iter()
        .collect();
        assert_eq!(uniq.len(), 5, "all error classes must produce distinct messages");
    }

    #[test]
    fn s4_import_keeps_distinct_folders_for_non_latin_characters() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_s4_non_latin_import_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let make_json = |player: &str| {
            format!(
                r#"{{
                    "version": "1210-01",
                    "simbot": {{ "charClass": "mage", "player": "{player}" }},
                    "sim": {{
                        "options": {{ "fight_style": "Patchwerk", "desired_targets": 1 }},
                        "players": [{{
                            "name": "{player}",
                            "specialization": "Frost Mage",
                            "collected_data": {{ "dps": {{ "mean": 100000.0, "mean_std_dev": 50.0 }} }}
                        }}],
                        "profilesets": {{ "results": [] }}
                    }}
                }}"#
            )
        };

        let a = import_json_bytes(make_json("Артас").as_bytes(), &base, Some("run1")).unwrap();
        let b = import_json_bytes(make_json("Сильвана").as_bytes(), &base, Some("run1")).unwrap();
        assert_ne!(a.char_key, b.char_key);
        assert!(a.char_key.starts_with("mage/frost_"));
        assert!(b.char_key.starts_with("mage/frost_"));

        let chars = runs::discover(&base);
        assert_eq!(chars.len(), 2);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn sim15_sim4_sanitize_imported_profilesets_preserves_named_items_whitespace_and_embellishments() {
        let raw = "profileset.\"bag_neck\"+=neck=Pendant of Malefic Fury, id=251142, ilevel=341, embellishment=arcanoweave_lining\n\
profileset.\"bad_smuggle\"+=neck=,id=999999 html=smuggled.html\n\
profileset.\"bad_head_smuggle\"+=head=Bad html=evil.html,id=12345\n";
        let clean = sanitize_imported_profilesets(raw).unwrap();
        assert!(
            clean.contains(
                "profileset.\"bag_neck\"+=neck=,id=251142,ilevel=341,embellishment=arcanoweave_lining\n"
            ),
            "expected named item + embellishment to survive sanitization:\n{clean}"
        );
        assert!(!clean.contains("999999"));
        assert!(!clean.contains("smuggled"));
        assert!(!clean.contains("12345"));
    }

    #[test]
    fn sim16_synthesizes_droptimizer_meta_even_with_simbot_input_and_checks_ilvl_bounds() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_sim16_meta_bounds_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let rb_dir = base.join("shared").join("raidbots");
        fs::create_dir_all(&rb_dir).unwrap();
        fs::write(
            rb_dir.join("rb_instances.json"),
            r#"[{"id":-1,"name":"M+","type":"dungeon","encounters":[{"id":1030,"name":"Temple"}]},{"id":1030,"name":"Temple","type":"dungeon","encounters":[{"id":2144,"name":"Galvazzt"}]}]"#,
        )
        .unwrap();
        fs::write(
            rb_dir.join("rb_equippable-items.json"),
            r#"[{"id":158366,"name":"Charged Sandstone Band","sources":[{"instanceId":1030,"encounterId":2144},{"instanceId":-1,"encounterId":1030}]}]"#,
        )
        .unwrap();

        let dropt_json = r#"{
            "version": "1210-01",
            "simbot": {
                "charClass": "hunter",
                "player": "Nemranger",
                "input": "profileset.\"1030/mythic-plus/2144/158366/334\"+=finger1=Charged Sandstone Band,id=158366,ilevel=334\nprofileset.\"1030/mythic-plus/2144/158366/12854\"+=finger1=Charged Sandstone Band,id=158366,bonus_id=12854\n"
            },
            "sim": {
                "options": { "fight_style": "Patchwerk", "desired_targets": 1 },
                "players": [{
                    "name": "Nemranger",
                    "specialization": "Marksmanship Hunter",
                    "collected_data": { "dps": { "mean": 150000.0, "mean_std_dev": 100.0 } },
                    "gear": {
                        "finger1": { "name": "old_signet", "encoded_item": "old,id=900", "ilevel": 320 }
                    }
                }],
                "profilesets": {
                    "results": [
                        { "name": "1030/mythic-plus/2144/158366/334", "mean": 155000.0, "stddev": 300.0, "iterations": 1000 },
                        { "name": "1030/mythic-plus/2144/158366/12854", "mean": 154000.0, "stddev": 300.0, "iterations": 1000 }
                    ]
                }
            }
        }"#;
        let res = import_json_bytes(dropt_json.as_bytes(), &base, Some("rb_sim16_test")).unwrap();
        let chars = runs::discover(&base);
        let run = chars[0]
            .runs
            .iter()
            .find(|r| r.id == res.run_id)
            .expect("imported run found");
        let meta_path = run.meta.as_ref().expect("meta.json must be synthesized even when .simc was written");
        let meta = runs::read_meta(meta_path).unwrap();
        assert_eq!(meta.len(), 2);
        assert_eq!(meta[0].item, "Charged Sandstone Band");
        assert_eq!(meta[0].slot, "finger1");
        assert_eq!(meta[0].source, "M+");
        assert_eq!(meta[0].boss, "Temple / Galvazzt");
        assert_eq!(meta[0].ilvl, Some(334));
        // Out-of-bounds bonus ID 12854 must NOT be treated as an ilvl.
        assert_eq!(meta[1].ilvl, None);

        // Verify F4: ranking preserves known slot AND equipped replacement item name!
        let db = ItemDb::from_raidbots(&rb_dir).unwrap();
        let inputs = Inputs::load(&run.dir);
        let rep = rank::build(run, &Context { db: &db, inputs: &inputs }, Focus::Raid);
        assert_eq!(rep.rows[0].slot.as_deref(), Some("finger1"));
        assert_eq!(rep.rows[0].replaces.as_deref(), Some("Old Signet"));
        assert!(rep.rows[0].subtitle.contains("Ring 1"));

        // Also verify rank.rs fallback when an existing _meta.json has empty slot="".
        let empty_slot_meta = serde_json::json!([{
            "name": "1030/mythic-plus/2144/158366/334",
            "slot": "",
            "kind": "drop",
            "id": 158366,
            "item": "Charged Sandstone Band",
            "source": "M+",
            "boss": "Temple / Galvazzt",
            "owned": false,
            "ilvl": 334
        }]);
        fs::write(meta_path, serde_json::to_vec_pretty(&empty_slot_meta).unwrap()).unwrap();
        let rep_fallback = rank::build(run, &Context { db: &db, inputs: &inputs }, Focus::Raid);
        assert_eq!(rep_fallback.rows[0].slot.as_deref(), Some("finger1"));
        assert_eq!(rep_fallback.rows[0].replaces.as_deref(), Some("Old Signet"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn b1_import_rejects_empty_binary_invalid_utf8_truncated_and_wrong_version_json() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_b1_bad_imports_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("root");
        let src_dir = base.join("src");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&src_dir).unwrap();

        let cases: &[(&str, &[u8])] = &[
            ("empty.json", b""),
            ("binary.json", &[0x00, 0xFF, 0xFE, 0x80, 0x13, 0x37]),
            ("truncated.json", br#"{"version":"1210","sim":{"players":[{"name":"Nem""#),
            ("wrong_schema.json", br#"{"raidbots_v99":true,"results":[]}"#),
            ("no_players.json", br#"{"version":"1210","sim":{"players":[]}}"#),
        ];
        for (name, bytes) in cases {
            let p = src_dir.join(name);
            fs::write(&p, bytes).unwrap();
            let (msg, _) = import_local_json(&p, &root).unwrap_err();
            assert_eq!(msg, copy::ERR_INVALID_LOCAL_JSON, "failed case {name}");
        }
        // None of the failed imports may create character runs on disk.
        assert!(runs::discover(&root).is_empty());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn b1_repeated_local_and_raidbots_imports_are_idempotent_with_no_duplicate_runs() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_b1_idempotent_imports_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("root");
        let src_dir = base.join("src");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&src_dir).unwrap();

        let sample = r#"{
            "version": "1210-01",
            "simbot": { "charClass": "rogue", "player": "Nemreaper" },
            "sim": {
                "options": { "fight_style": "Patchwerk", "desired_targets": 1 },
                "players": [{
                    "name": "Nemreaper",
                    "specialization": "Subtlety Rogue",
                    "collected_data": { "dps": { "mean": 100000.0, "mean_std_dev": 50.0 } }
                }],
                "profilesets": { "results": [] }
            }
        }"#;
        let local_file = src_dir.join("repeat_1t.json");
        fs::write(&local_file, sample).unwrap();

        let r1 = import_local_json(&local_file, &root).unwrap();
        let r2 = import_local_json(&local_file, &root).unwrap();
        assert_eq!(r1.run_id, r2.run_id);

        let rb_id = raidbots_run_id("AbCdEf123456");
        let u1 = import_json_bytes(sample.as_bytes(), &root, Some(&rb_id)).unwrap();
        let u2 = import_json_bytes(sample.as_bytes(), &root, Some(&rb_id)).unwrap();
        assert_eq!(u1.run_id, u2.run_id);

        let chars = runs::discover(&root);
        assert_eq!(chars.len(), 1);
        assert_eq!(chars[0].runs.len(), 2, "expected 1 local + 1 raidbots run with zero duplicates");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn b1_raidbots_fetch_error_messages_cover_too_large_io_and_offline() {
        assert!(raidbots_fetch_error_message(&FetchError::TooLarge(50 * 1024 * 1024)).contains("50 MB"));
        assert_eq!(
            raidbots_fetch_error_message(&FetchError::Io("disk full".into())),
            copy::ERR_INVALID_RAIDBOTS_URL
        );
        assert!(raidbots_fetch_error_message(&FetchError::Transport("connection refused".into())).contains("offline"));
    }
}
