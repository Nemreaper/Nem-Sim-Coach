//! Cross-platform SimulationCraft (`simc`) auto-detector/verifier, strict HTTPS-only Raidbots
//! static data downloader, and persistent settings.
//!
//! Strict MIT & security compliance: SimulationCraft (GPL-3.0) is never bundled in this repository
//! or release archives, and is never downloaded by this app. Users install SimulationCraft directly
//! from official `https://www.simulationcraft.org/download.html`, and Nem Sim Coach auto-detects or
//! browses to the local `simc` executable and runs it strictly as an external subprocess.
use crate::atomic_fs::{BatchOp, StagingDir, commit_batch, write_atomic_bytes, ymd};
use crate::net_http::{
    FetchError, FetchOptions, RAIDBOTS_BONUSES_PATH, RAIDBOTS_BONUSES_URL,
    RAIDBOTS_EQUIPPABLE_PATH, RAIDBOTS_EQUIPPABLE_URL, RAIDBOTS_INSTANCES_PATH,
    RAIDBOTS_INSTANCES_URL, UrlPolicy, build_default_http_agent, fetch_to_writer, open_https_url,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant, SystemTime};
use url::Url;

/// Verbatim user-facing copy (Section 1 / 3. Publisher contract + B1 setup copy).
pub mod copy {
    pub const SETUP_HEADLINE: &str = "Set up SimulationCraft & item data";
    pub const SETUP_EXPLANATION: &str = "Install SimulationCraft from simulationcraft.org for local sims, and download Raidbots item data over HTTPS to resolve item names and drop sources.";
    pub const BTN_GET_SIMC: &str = "Get SimulationCraft";
    pub const BTN_VERIFY_SIMC: &str = "Verify & Use";
    pub const BTN_RESCAN_SIMC: &str = "Re-scan";
    pub const BTN_BROWSE_SIMC: &str = "Browse local simc…";
    pub const BTN_RESET_SIMC: &str = "Reset";
    pub const BTN_DOWNLOAD_RAIDBOTS_DATA: &str = "Download Raidbots Data";
    pub const BTN_REFRESH_DATA: &str = "Refresh item data";
    pub const STATUS_NOT_FOUND: &str = "Not found";
    pub const STATUS_UNVERIFIED: &str = "Found (unverified)";
    pub const STATUS_CHECKING: &str = "Checking…";
    pub const STATUS_NOT_INSTALLED: &str = "Not installed";
    pub const STATUS_READY: &str = "Ready";
    pub const STATUS_DOWNLOADING: &str = "Downloading…";
    pub const ATTRIBUTION_NOTE: &str = "Raidbots item data and reports download directly over HTTPS. SimulationCraft (GPL-3.0) installs from official simulationcraft.org and is auto-detected locally.";
    pub const TAB_LOCAL_SIM: &str = "Run Local Sim";
    pub const TAB_IMPORT_RAIDBOTS: &str = "Import Raidbots Report";
    pub const SIMC_PLACEHOLDER: &str = "Paste output from the in-game /simc addon…";
    pub const BTN_PASTE_CLIPBOARD: &str = "Paste from Clipboard";
    pub const BTN_RUN_LOCAL_SIM: &str = "Run Local Sim";
    pub const BTN_CANCEL: &str = "Cancel";
    pub const RAIDBOTS_URL_PLACEHOLDER: &str = "https://www.raidbots.com/simbot/report/...";
    pub const BTN_IMPORT_REPORT: &str = "Import Report";
    pub const BTN_OPEN_LOCAL_JSON: &str = "Open local JSON…";

    pub use engine::simc_profile::ERR_INVALID_SIMC;
    pub const ERR_MISSING_SIMC: &str = "SimulationCraft wasn't found. Click Get SimulationCraft to install it, then Re-scan, or choose Browse local simc…";
    pub const ERR_INVALID_RAIDBOTS_URL: &str = "Couldn't load that Raidbots report. Check that the link is a public raidbots.com/simbot/report/ URL and try again.";
    pub const ERR_INVALID_LOCAL_JSON: &str = "Couldn't read that file as SimulationCraft json2 output. Pick a valid .json report from SimulationCraft or Raidbots.";
    pub const ERR_DOWNLOAD_INTERRUPTED: &str = "Download was interrupted. Check your connection and click Download Raidbots Data to retry.";
    pub const ERR_CANCELLED: &str = "Sim cancelled.";
    pub const ERR_SIM_PROCESS: &str = "SimulationCraft exited with an error. Check the log details below and verify your /simc text.";
}

/// Official SimulationCraft download page opened in the user's default browser.
pub const SIMC_DOWNLOAD_PAGE_URL: &str = "https://www.simulationcraft.org/download.html";

/// Hard deadline for verifying a SimulationCraft binary via `simc display_build=1`.
pub const VERIFY_SIMC_TIMEOUT: Duration = Duration::from_secs(5);
/// Hard aggregate stdout+stderr byte cap when verifying a SimulationCraft binary.
pub const VERIFY_SIMC_MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// 100 MB cap for Raidbots static JSONs (live equippable-items.json is ~53.4 MB).
pub const MAX_RAIDBOTS_STATIC_BYTES: u64 = 100 * 1024 * 1024;
/// 50 MB cap for Raidbots report `data.json` and local JSON imports.
pub const MAX_RAIDBOTS_REPORT_BYTES: u64 = 50 * 1024 * 1024;

#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Opens the hardcoded official SimulationCraft download page (`https://www.simulationcraft.org/download.html`)
/// in the user's default browser using Defender-safe native URL opening (`ShellExecuteW` / `open` / `xdg-open`).
pub fn open_simc_download_page() -> Result<(), String> {
    let url = Url::parse(SIMC_DOWNLOAD_PAGE_URL).map_err(|e| e.to_string())?;
    open_https_url(&url)
}

/// Persistent user settings stored at `<app_data>/settings.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub custom_simc_path: Option<PathBuf>,
    pub simc_version_banner: Option<String>,
    pub raidbots_date: Option<String>,
    pub setup_banner_dismissed: bool,
}

impl AppSettings {
    pub fn path(app_data: &Path) -> PathBuf {
        app_data.join("settings.json")
    }

    pub fn load(app_data: &Path) -> Self {
        let p = Self::path(app_data);
        let Ok(text) = fs::read_to_string(&p) else {
            return Self::default();
        };
        serde_json::from_str(&text).unwrap_or_default()
    }

    pub fn save(&self, app_data: &Path) -> Result<(), String> {
        fs::create_dir_all(app_data).map_err(|e| format!("create settings dir: {e}"))?;
        let dst = Self::path(app_data);
        let bytes =
            serde_json::to_vec_pretty(self).map_err(|e| format!("serialize settings: {e}"))?;
        write_atomic_bytes(&dst, &bytes)
    }
}

/// Checks whether both static Raidbots data files exist under `root/shared/raidbots`
/// and returns `(ready, mtime_ymd_date)` using two metadata lookups.
pub fn probe_raidbots_data(root: &Path) -> (bool, Option<String>) {
    let dir = root.join("shared").join("raidbots");
    let inst_ok = dir.join("rb_instances.json").is_file();
    let eq_meta = fs::metadata(dir.join("rb_equippable-items.json")).ok();
    let eq_ok = eq_meta.as_ref().is_some_and(|m| m.is_file());
    let ready = inst_ok && eq_ok;
    let mtime_date = if ready {
        eq_meta.and_then(|m| m.modified().ok()).map(ymd)
    } else {
        None
    };
    (ready, mtime_date)
}

/// Checks whether `root/shared/raidbots/rb_bonuses.json` exists as a regular file.
/// Used off the UI thread (e.g. `model.rs`) without altering `probe_raidbots_data`'s signature.
pub fn probe_raidbots_bonuses(root: &Path) -> bool {
    root.join("shared")
        .join("raidbots")
        .join("rb_bonuses.json")
        .is_file()
}

/// Canonical path for persistent Weekly Plan preferences (`<app_data>/weekly_plan.json`).
pub fn weekly_plan_store_path(app_data: &Path) -> PathBuf {
    app_data.join("weekly_plan.json")
}

/// Canonical root directory for R7 (Raidbots CDN / Wago builds) and R11 (Bloodmallet) disk caches
/// (`<app_data>/cache`).
#[allow(dead_code)]
pub fn cdn_cache_root(app_data: &Path) -> PathBuf {
    app_data.join("cache")
}

/// Loads `WeeklyPlanStore` from `path`. Missing file returns `WeeklyPlanStore::default()`
/// (`version: 1`). Corrupt JSON or unknown schema `version != 1` atomically backs up the bad
/// payload to `<path>.corrupt` (overwriting any prior `.corrupt` cleanly per `WP-N2`) and returns
/// default state plus a user-facing amber warning string.
pub fn load_weekly_plan_store_at(
    path: &Path,
) -> (engine::weekly_plan::WeeklyPlanStore, Option<String>) {
    use engine::weekly_plan::{WEEKLY_PLAN_STORE_VERSION, WeeklyPlanStore};

    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (WeeklyPlanStore::default(), None);
        }
        Err(e) => {
            return (
                WeeklyPlanStore::default(),
                Some(format!(
                    "Could not read Weekly Plan settings ({e}); using defaults."
                )),
            );
        }
    };

    match serde_json::from_slice::<WeeklyPlanStore>(&bytes) {
        Ok(store) if store.version == WEEKLY_PLAN_STORE_VERSION => (store, None),
        other => {
            let reason = match other {
                Ok(st) => format!("unsupported schema version {}", st.version),
                Err(e) => format!("corrupt JSON ({e})"),
            };
            let mut corrupt_os = path.as_os_str().to_os_string();
            corrupt_os.push(".corrupt");
            let corrupt_path = PathBuf::from(corrupt_os);
            let backup_note = match write_atomic_bytes(&corrupt_path, &bytes) {
                Ok(()) => format!(
                    "backed up to {}",
                    corrupt_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("weekly_plan.json.corrupt")
                ),
                Err(e) => format!("backup failed ({e})"),
            };
            let default_store = WeeklyPlanStore::default();
            let _ = save_weekly_plan_store_at(path, &default_store);
            (
                default_store,
                Some(format!(
                    "Weekly Plan settings had {reason}; {backup_note} and reset to defaults."
                )),
            )
        }
    }
}

/// Atomically persists `WeeklyPlanStore` to `path` (creating parent directories if needed).
pub fn save_weekly_plan_store_at(
    path: &Path,
    store: &engine::weekly_plan::WeeklyPlanStore,
) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| format!("create weekly plan store dir: {e}"))?;
    }
    let bytes = serde_json::to_vec_pretty(store)
        .map_err(|e| format!("serialize weekly plan store: {e}"))?;
    write_atomic_bytes(path, &bytes)
}

/// Verified local SimulationCraft installation details.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectedSimc {
    pub path: PathBuf,
    pub banner: String,
    pub version: Option<String>,
    pub is_custom: bool,
}

/// Status of local SimulationCraft detection/verification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SimcState {
    NotFound,
    Checking,
    Unverified {
        path: PathBuf,
    },
    Ready {
        version: Option<String>,
        path: PathBuf,
        is_custom: bool,
    },
}

impl SimcState {
    pub fn pill_text(&self) -> String {
        match self {
            SimcState::NotFound => copy::STATUS_NOT_FOUND.to_string(),
            SimcState::Checking => copy::STATUS_CHECKING.to_string(),
            SimcState::Unverified { .. } => copy::STATUS_UNVERIFIED.to_string(),
            SimcState::Ready {
                version: Some(v), ..
            } if !v.is_empty() => format!("{} ({v})", copy::STATUS_READY),
            SimcState::Ready { .. } => copy::STATUS_READY.to_string(),
        }
    }
}

/// Status of Raidbots static item data (`rb_equippable-items.json`, `rb_instances.json`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DataState {
    NotInstalled,
    Downloading,
    Ready(Option<String>),
}

impl DataState {
    pub fn pill_text(&self) -> &'static str {
        match self {
            DataState::NotInstalled => copy::STATUS_NOT_INSTALLED,
            DataState::Downloading => copy::STATUS_DOWNLOADING,
            DataState::Ready(_) => copy::STATUS_READY,
        }
    }
}

/// Extracts a concise version token (e.g. `1210-01`) from a `simc display_build=1` banner.
pub fn extract_simc_version(banner: &str) -> Option<String> {
    let mut tokens = banner.split_whitespace();
    while let Some(tok) = tokens.next() {
        if tok.eq_ignore_ascii_case("simulationcraft") {
            let ver = tokens.next()?.trim_matches(|c: char| {
                !c.is_ascii_alphanumeric() && c != '.' && c != '-' && c != '_'
            });
            if !ver.is_empty() && ver.len() <= 32 {
                return Some(ver.to_string());
            }
        }
    }
    None
}

/// Normalizes a user-selected or candidate path to the actual `simc` executable:
/// - If `picked` is a regular file (or symlink to one), returns it directly.
/// - If `picked` is a macOS `SimulationCraft.app` bundle directory, resolves
///   `<picked>/Contents/MacOS/simc`.
/// - If `picked` is a directory containing `SimulationCraft.app`, resolves
///   `<picked>/SimulationCraft.app/Contents/MacOS/simc`.
/// - If `picked` is a directory containing `simc.exe` or `simc`, resolves that binary.
pub fn resolve_simc_path(picked: &Path) -> Option<PathBuf> {
    resolve_simc_path_for_os(picked, std::env::consts::OS)
}

pub fn resolve_simc_path_for_os(picked: &Path, target_os: &str) -> Option<PathBuf> {
    if picked.is_file() {
        return Some(picked.to_path_buf());
    }
    if !picked.is_dir() {
        return None;
    }

    // 1. macOS SimulationCraft.app bundle selected directly.
    let inside_app = picked.join("Contents").join("MacOS").join("simc");
    if inside_app.is_file() {
        return Some(inside_app);
    }

    // 2. Directory containing SimulationCraft.app bundle.
    let nested_app = picked
        .join("SimulationCraft.app")
        .join("Contents")
        .join("MacOS")
        .join("simc");
    if nested_app.is_file() {
        return Some(nested_app);
    }

    // 3. Directory directly containing simc(.exe), preferring the host platform name first.
    let names = if target_os == "windows" {
        ["simc.exe", "simc"]
    } else {
        ["simc", "simc.exe"]
    };
    for name in names {
        let candidate = picked.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    None
}

/// Environment inputs for cross-platform `simc` candidate discovery (parameterized for unit tests).
#[derive(Clone, Debug, Default)]
pub struct ScanEnv {
    pub custom_path: Option<PathBuf>,
    pub path_dirs: Vec<PathBuf>,
    pub local_app_data: Option<PathBuf>,
    pub user_home: Option<PathBuf>,
}

impl ScanEnv {
    pub fn from_system(custom_path: Option<PathBuf>) -> Self {
        let path_dirs = std::env::var_os("PATH")
            .map(|v| std::env::split_paths(&v).collect())
            .unwrap_or_default();
        #[cfg(windows)]
        let local_app_data = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
        #[cfg(not(windows))]
        let local_app_data = None;
        #[cfg(windows)]
        let user_home = std::env::var_os("USERPROFILE").map(PathBuf::from);
        #[cfg(not(windows))]
        let user_home = std::env::var_os("HOME").map(PathBuf::from);
        Self {
            custom_path,
            path_dirs,
            local_app_data,
            user_home,
        }
    }
}

fn push_unique(out: &mut Vec<PathBuf>, seen: &mut HashSet<String>, path: PathBuf, fold_case: bool) {
    let raw = path.to_string_lossy();
    let key = if fold_case {
        raw.to_ascii_lowercase()
    } else {
        raw.into_owned()
    };
    if seen.insert(key) {
        out.push(path);
    }
}

/// Ordered Windows `simc.exe` candidate search list (saved trusted path first, then standard
/// install locations — Downloads folders are never searched automatically).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn windows_simc_candidates(env: &ScanEnv) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    if let Some(custom) = &env.custom_path {
        let resolved =
            resolve_simc_path_for_os(custom, "windows").unwrap_or_else(|| custom.clone());
        push_unique(&mut out, &mut seen, resolved, true);
    }

    // 1. PATH (simc.exe)
    for dir in &env.path_dirs {
        if !dir.as_os_str().is_empty() {
            push_unique(&mut out, &mut seen, dir.join("simc.exe"), true);
        }
    }

    // 2. %LOCALAPPDATA%\Programs\SimulationCraft\simc.exe
    if let Some(lad) = &env.local_app_data {
        push_unique(
            &mut out,
            &mut seen,
            lad.join("Programs")
                .join("SimulationCraft")
                .join("simc.exe"),
            true,
        );
    }

    // 3. C:\Program Files\SimulationCraft\simc.exe
    push_unique(
        &mut out,
        &mut seen,
        PathBuf::from(r"C:\Program Files\SimulationCraft\simc.exe"),
        true,
    );

    // 4. C:\Program Files (x86)\SimulationCraft\simc.exe
    push_unique(
        &mut out,
        &mut seen,
        PathBuf::from(r"C:\Program Files (x86)\SimulationCraft\simc.exe"),
        true,
    );

    // 5. C:\SimulationCraft\simc.exe
    push_unique(
        &mut out,
        &mut seen,
        PathBuf::from(r"C:\SimulationCraft\simc.exe"),
        true,
    );

    // 6. %USERPROFILE%\SimulationCraft\simc.exe
    if let Some(home) = &env.user_home {
        push_unique(
            &mut out,
            &mut seen,
            home.join("SimulationCraft").join("simc.exe"),
            true,
        );
    }

    // 7. %LOCALAPPDATA%\NemSimCoach\simc\simc.exe
    if let Some(lad) = &env.local_app_data {
        push_unique(
            &mut out,
            &mut seen,
            lad.join("NemSimCoach").join("simc").join("simc.exe"),
            true,
        );
    }

    out
}

/// Ordered macOS `simc` candidate search list (saved trusted path first, then standard
/// install locations — Downloads folders are never searched automatically).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn macos_simc_candidates(env: &ScanEnv) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    if let Some(custom) = &env.custom_path {
        let resolved = resolve_simc_path_for_os(custom, "macos").unwrap_or_else(|| custom.clone());
        push_unique(&mut out, &mut seen, resolved, false);
    }

    // 1. PATH (simc)
    for dir in &env.path_dirs {
        if !dir.as_os_str().is_empty() {
            push_unique(&mut out, &mut seen, dir.join("simc"), false);
        }
    }

    // 2. /Applications/SimulationCraft.app/Contents/MacOS/simc
    push_unique(
        &mut out,
        &mut seen,
        PathBuf::from("/Applications/SimulationCraft.app/Contents/MacOS/simc"),
        false,
    );

    // 3. ~/Applications/SimulationCraft.app/Contents/MacOS/simc
    if let Some(home) = &env.user_home {
        push_unique(
            &mut out,
            &mut seen,
            home.join("Applications")
                .join("SimulationCraft.app")
                .join("Contents")
                .join("MacOS")
                .join("simc"),
            false,
        );
    }

    // 4. /opt/homebrew/bin/simc
    push_unique(
        &mut out,
        &mut seen,
        PathBuf::from("/opt/homebrew/bin/simc"),
        false,
    );

    // 5. /usr/local/bin/simc
    push_unique(
        &mut out,
        &mut seen,
        PathBuf::from("/usr/local/bin/simc"),
        false,
    );

    out
}

/// Ordered candidate search list for the active compilation target OS.
pub fn platform_simc_candidates(env: &ScanEnv) -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        windows_simc_candidates(env)
    }
    #[cfg(target_os = "macos")]
    {
        macos_simc_candidates(env)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        if let Some(custom) = &env.custom_path {
            let resolved = resolve_simc_path_for_os(custom, std::env::consts::OS)
                .unwrap_or_else(|| custom.clone());
            push_unique(&mut out, &mut seen, resolved, false);
        }
        for dir in &env.path_dirs {
            if !dir.as_os_str().is_empty() {
                push_unique(&mut out, &mut seen, dir.join("simc"), false);
            }
        }
        push_unique(
            &mut out,
            &mut seen,
            PathBuf::from("/usr/local/bin/simc"),
            false,
        );
        push_unique(&mut out, &mut seen, PathBuf::from("/usr/bin/simc"), false);
        out
    }
}

/// Result of startup SimulationCraft check: only an explicitly saved trusted path may be
/// executed on startup; any newly discovered standard candidate is returned unverified.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartupSimcOutcome {
    Verified(DetectedSimc),
    UnverifiedCandidate(PathBuf),
    NotFound,
}

/// Passive, existence-only discovery of the first standard `simc` candidate.
/// NEVER spawns or executes any candidate binary.
pub fn discover_simc_candidate_passive(
    env: &ScanEnv,
    cancel: &AtomicBool,
) -> Result<Option<PathBuf>, String> {
    let candidates = platform_simc_candidates(env);
    for cand in candidates {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        if let Some(bin) = resolve_simc_path(&cand) {
            return Ok(Some(bin));
        }
    }
    Ok(None)
}

/// Startup SimulationCraft check:
/// - If `env.custom_path` holds a previously confirmed/saved path, verifies ONLY that saved path
///   using `verify_fn`.
/// - If no saved path is present (or the saved path no longer verifies), performs existence-only
///   passive discovery and NEVER executes any other candidate binary.
pub fn startup_simc_check_with<F>(
    env: &ScanEnv,
    cancel: &AtomicBool,
    mut verify_fn: F,
) -> Result<StartupSimcOutcome, String>
where
    F: FnMut(&Path) -> Result<String, String>,
{
    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }
    if let Some(saved) = &env.custom_path {
        if let Some(bin) = resolve_simc_path(saved)
            && let Ok(banner) = verify_fn(&bin)
        {
            let version = extract_simc_version(&banner);
            return Ok(StartupSimcOutcome::Verified(DetectedSimc {
                path: bin,
                banner,
                version,
                is_custom: true,
            }));
        }
        // Saved trusted path missing or invalid: fall back to passive existence-only check on
        // standard locations (never auto-executing newly discovered binaries).
        let passive_env = ScanEnv {
            custom_path: None,
            path_dirs: env.path_dirs.clone(),
            local_app_data: env.local_app_data.clone(),
            user_home: env.user_home.clone(),
        };
        return match discover_simc_candidate_passive(&passive_env, cancel)? {
            Some(cand) => Ok(StartupSimcOutcome::UnverifiedCandidate(cand)),
            None => Ok(StartupSimcOutcome::NotFound),
        };
    }
    match discover_simc_candidate_passive(env, cancel)? {
        Some(cand) => Ok(StartupSimcOutcome::UnverifiedCandidate(cand)),
        None => Ok(StartupSimcOutcome::NotFound),
    }
}

/// Startup check using the real bounded `verify_simc_binary` verifier for saved trusted paths only.
pub fn startup_simc_check(
    env: &ScanEnv,
    cancel: &AtomicBool,
) -> Result<StartupSimcOutcome, String> {
    startup_simc_check_with(env, cancel, verify_simc_binary)
}

/// Scans `env` candidates in priority order and returns the first binary that passes bounded
/// `simc display_build=1` verification. Only invoked on explicit user `Re-scan`.
pub fn scan_for_simc(env: &ScanEnv, cancel: &AtomicBool) -> Result<Option<DetectedSimc>, String> {
    let custom_resolved = env.custom_path.as_deref().and_then(resolve_simc_path);
    let candidates = platform_simc_candidates(env);
    for cand in candidates {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let Some(bin) = resolve_simc_path(&cand) else {
            continue;
        };
        let is_custom = custom_resolved
            .as_deref()
            .is_some_and(|c| c == bin.as_path());
        if let Ok(banner) = verify_simc_binary(&bin) {
            let version = extract_simc_version(&banner);
            return Ok(Some(DetectedSimc {
                path: bin,
                banner,
                version,
                is_custom,
            }));
        }
    }
    Ok(None)
}

fn read_pipe_bounded<R: Read + Send + 'static>(
    mut reader: R,
    max_total_bytes: usize,
    total_bytes: Arc<AtomicUsize>,
    exceeded: Arc<AtomicBool>,
    tx: Sender<Vec<u8>>,
) {
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let mut allowed = 0usize;
                    let mut hit_cap = false;
                    let _ = total_bytes.fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                        if cur >= max_total_bytes {
                            allowed = 0;
                            hit_cap = true;
                            Some(cur)
                        } else if cur.saturating_add(n) > max_total_bytes {
                            allowed = max_total_bytes - cur;
                            hit_cap = true;
                            Some(max_total_bytes)
                        } else {
                            allowed = n;
                            hit_cap = false;
                            Some(cur + n)
                        }
                    });
                    if allowed > 0 {
                        out.extend_from_slice(&buf[..allowed]);
                    }
                    if hit_cap {
                        exceeded.store(true, Ordering::Release);
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = tx.send(out);
    });
}

fn collect_pipe_with_deadline(
    rx: Option<Receiver<Vec<u8>>>,
    deadline: Instant,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let Some(rx) = rx else {
        return Ok(Vec::new());
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    match rx.recv_timeout(remaining) {
        Ok(bytes) => Ok(bytes),
        Err(RecvTimeoutError::Timeout) => Err(format!(
            "simc verification timed out after {:.1}s",
            timeout.as_secs_f64()
        )),
        Err(RecvTimeoutError::Disconnected) => Ok(Vec::new()),
    }
}

/// Runs `cmd` with a hard wall-clock deadline (covering both child execution and pipe draining)
/// and a true aggregate stdout+stderr byte cap, killing and reaping the child process if either
/// limit is exceeded.
pub fn run_command_bounded(
    cmd: &mut Command,
    timeout: Duration,
    max_output_bytes: usize,
) -> Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>), String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let deadline = Instant::now() + timeout;
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to run binary: {e}"))?;
    let total_bytes = Arc::new(AtomicUsize::new(0));
    let exceeded = Arc::new(AtomicBool::new(false));
    let out_rx = child.stdout.take().map(|s| {
        let (tx, rx) = channel();
        read_pipe_bounded(
            s,
            max_output_bytes,
            total_bytes.clone(),
            exceeded.clone(),
            tx,
        );
        rx
    });
    let err_rx = child.stderr.take().map(|s| {
        let (tx, rx) = channel();
        read_pipe_bounded(
            s,
            max_output_bytes,
            total_bytes.clone(),
            exceeded.clone(),
            tx,
        );
        rx
    });

    let status = loop {
        if exceeded.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            // Do not block on pipe reader threads in case a grandchild inherited stdout/stderr.
            return Err(format!(
                "simc verification output exceeded {max_output_bytes} byte limit"
            ));
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "simc verification timed out after {:.1}s",
                        timeout.as_secs_f64()
                    ));
                }
                let sleep_for =
                    Duration::from_millis(10).min(deadline.saturating_duration_since(now));
                std::thread::sleep(sleep_for);
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("failed waiting on simc verification: {e}"));
            }
        }
    };

    let stdout = collect_pipe_with_deadline(out_rx, deadline, timeout)?;
    let stderr = collect_pipe_with_deadline(err_rx, deadline, timeout)?;
    if exceeded.load(Ordering::Acquire)
        || stdout.len().saturating_add(stderr.len()) > max_output_bytes
    {
        return Err(format!(
            "simc verification output exceeded {max_output_bytes} byte limit"
        ));
    }
    Ok((status, stdout, stderr))
}

/// Validates a `simc` binary by invoking `simc display_build=1` with a bounded deadline (5s)
/// and bounded stdout/stderr cap (64 KB).
pub fn verify_simc_binary(path: &Path) -> Result<String, String> {
    verify_simc_binary_with_limits(path, VERIFY_SIMC_TIMEOUT, VERIFY_SIMC_MAX_OUTPUT_BYTES)
}

pub fn verify_simc_binary_with_limits(
    path: &Path,
    timeout: Duration,
    max_output_bytes: usize,
) -> Result<String, String> {
    let mut cmd = Command::new(path);
    cmd.arg("display_build=1");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let (status, out_bytes, err_bytes) = run_command_bounded(&mut cmd, timeout, max_output_bytes)?;
    let stdout = String::from_utf8_lossy(&out_bytes).trim().to_string();
    let stderr = String::from_utf8_lossy(&err_bytes).trim().to_string();
    let combined = match (stdout.is_empty(), stderr.is_empty()) {
        (true, _) => stderr,
        (false, true) => stdout,
        (false, false) => format!("{stdout}\n{stderr}"),
    };
    if !status.success() {
        return Err(format!("simc verification exited {status}: {combined}"));
    }
    if !combined.to_ascii_lowercase().contains("simulationcraft") {
        return Err(format!(
            "binary did not report SimulationCraft build banner: {combined}"
        ));
    }
    let first_line = combined
        .lines()
        .find(|l| l.to_ascii_lowercase().contains("simulationcraft"))
        .unwrap_or(&combined)
        .trim()
        .to_string();
    Ok(first_line)
}

/// Messages sent from the background `simc` scanner/verifier to the UI thread.
#[derive(Clone, Debug)]
pub enum SimcMsg {
    StartupDone {
        outcome: StartupSimcOutcome,
    },
    ScanDone {
        detected: Option<DetectedSimc>,
        user_triggered: bool,
    },
    VerifyDone {
        result: Result<DetectedSimc, String>,
    },
    Cancelled,
}

pub struct SimcJobHandle {
    pub rx: Receiver<SimcMsg>,
    pub cancel: Arc<AtomicBool>,
}

impl SimcJobHandle {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Drop for SimcJobHandle {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Starts the startup SimulationCraft check off the UI thread:
/// - If a previously confirmed/trusted path is saved in settings, verifies ONLY that saved path.
/// - Otherwise runs existence-only passive discovery and NEVER executes any binary on startup.
pub fn start_startup_simc_check(
    saved_trusted_path: Option<PathBuf>,
    ctx: eframe::egui::Context,
) -> SimcJobHandle {
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    std::thread::spawn(move || {
        let env = ScanEnv::from_system(saved_trusted_path);
        match startup_simc_check(&env, &c) {
            Ok(outcome) => {
                if c.load(Ordering::Relaxed) {
                    let _ = tx.send(SimcMsg::Cancelled);
                } else {
                    let _ = tx.send(SimcMsg::StartupDone { outcome });
                }
            }
            Err(_) => {
                let _ = tx.send(SimcMsg::Cancelled);
            }
        }
        ctx.request_repaint();
    });
    SimcJobHandle { rx, cancel }
}

/// Starts a background cross-platform scan for an installed `simc` binary (checking any saved
/// custom path first, then standard OS install locations) off the UI thread.
pub fn start_simc_scan(
    custom_path: Option<PathBuf>,
    user_triggered: bool,
    ctx: eframe::egui::Context,
) -> SimcJobHandle {
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    std::thread::spawn(move || {
        let env = ScanEnv::from_system(custom_path);
        match scan_for_simc(&env, &c) {
            Ok(detected) => {
                if c.load(Ordering::Relaxed) {
                    let _ = tx.send(SimcMsg::Cancelled);
                } else {
                    let _ = tx.send(SimcMsg::ScanDone {
                        detected,
                        user_triggered,
                    });
                }
            }
            Err(_) => {
                let _ = tx.send(SimcMsg::Cancelled);
            }
        }
        ctx.request_repaint();
    });
    SimcJobHandle { rx, cancel }
}

/// Starts a background normalization + verification of a user-selected `simc` binary or macOS
/// `SimulationCraft.app` bundle so the UI thread never blocks.
pub fn start_verify_simc_binary(raw_path: PathBuf, ctx: eframe::egui::Context) -> SimcJobHandle {
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    std::thread::spawn(move || {
        if c.load(Ordering::Relaxed) {
            let _ = tx.send(SimcMsg::Cancelled);
            ctx.request_repaint();
            return;
        }
        let result = match resolve_simc_path(&raw_path) {
            Some(resolved) => verify_simc_binary(&resolved).map(|banner| {
                let version = extract_simc_version(&banner);
                DetectedSimc {
                    path: resolved,
                    banner,
                    version,
                    is_custom: true,
                }
            }),
            None => Err(format!(
                "Could not find a simc executable at {}",
                raw_path.display()
            )),
        };
        if c.load(Ordering::Relaxed) {
            let _ = tx.send(SimcMsg::Cancelled);
        } else {
            let _ = tx.send(SimcMsg::VerifyDone { result });
        }
        ctx.request_repaint();
    });
    SimcJobHandle { rx, cancel }
}

/// Messages sent from the background Raidbots HTTPS static item data downloader to the UI thread.
#[derive(Clone, Debug)]
pub enum EngineMsg {
    Progress {
        stage: String,
        done: u64,
        total: Option<u64>,
    },
    DownloadDone {
        raidbots_date: String,
    },
    Failed {
        message: String,
        details: String,
    },
    Cancelled,
}

pub struct EngineJobHandle {
    pub rx: Receiver<EngineMsg>,
    pub cancel: Arc<AtomicBool>,
}

impl EngineJobHandle {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Drop for EngineJobHandle {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Starts a strict HTTPS-only background download & atomic install of Raidbots static item data.
pub fn start_raidbots_data_download(root: PathBuf, ctx: eframe::egui::Context) -> EngineJobHandle {
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    std::thread::spawn(move || {
        run_raidbots_data_download(&root, &c, &tx, &ctx);
        ctx.request_repaint();
    });
    EngineJobHandle { rx, cancel }
}

fn send_progress(
    tx: &Sender<EngineMsg>,
    ctx: &eframe::egui::Context,
    stage: impl Into<String>,
    done: u64,
    total: Option<u64>,
) {
    let _ = tx.send(EngineMsg::Progress {
        stage: stage.into(),
        done,
        total,
    });
    ctx.request_repaint();
}

fn run_raidbots_data_download(
    root: &Path,
    cancel: &AtomicBool,
    tx: &Sender<EngineMsg>,
    ctx: &eframe::egui::Context,
) {
    let agent = build_default_http_agent();
    run_raidbots_data_download_with(
        root,
        cancel,
        tx,
        ctx,
        |url, expected_path, writer, on_progress| {
            fetch_to_writer(
                &agent,
                url,
                UrlPolicy::RaidbotsStatic(expected_path),
                FetchOptions::raidbots(MAX_RAIDBOTS_STATIC_BYTES),
                cancel,
                writer,
                on_progress,
            )
        },
    );
}

fn run_raidbots_data_download_with<F>(
    root: &Path,
    cancel: &AtomicBool,
    tx: &Sender<EngineMsg>,
    ctx: &eframe::egui::Context,
    mut fetch_file: F,
) where
    F: FnMut(
        &str,
        &'static str,
        &mut File,
        &mut dyn FnMut(u64, Option<u64>),
    ) -> Result<u64, FetchError>,
{
    let rb_dir = root.join("shared").join("raidbots");
    let staging = match StagingDir::create(&rb_dir, "rb-stage") {
        Ok(s) => s,
        Err(e) => {
            let _ = tx.send(EngineMsg::Failed {
                message: copy::ERR_DOWNLOAD_INTERRUPTED.into(),
                details: e,
            });
            return;
        }
    };
    #[derive(Clone, Copy)]
    enum RaidbotsJsonShape {
        Array,
        BonusesObject,
    }

    let files = [
        (
            RAIDBOTS_INSTANCES_URL,
            RAIDBOTS_INSTANCES_PATH,
            "rb_instances.json",
            "Downloading Raidbots instances.json…",
            RaidbotsJsonShape::Array,
        ),
        (
            RAIDBOTS_EQUIPPABLE_URL,
            RAIDBOTS_EQUIPPABLE_PATH,
            "rb_equippable-items.json",
            "Downloading Raidbots equippable-items.json…",
            RaidbotsJsonShape::Array,
        ),
        (
            RAIDBOTS_BONUSES_URL,
            RAIDBOTS_BONUSES_PATH,
            "rb_bonuses.json",
            "Downloading Raidbots bonuses.json…",
            RaidbotsJsonShape::BonusesObject,
        ),
    ];
    let mut batch_ops = Vec::new();
    for (url, expected_path, fname, label, shape) in files {
        let staged_file = staging.path().join(fname);
        let mut f = match File::create(&staged_file) {
            Ok(f) => f,
            Err(e) => {
                let _ = tx.send(EngineMsg::Failed {
                    message: copy::ERR_DOWNLOAD_INTERRUPTED.into(),
                    details: format!("create {fname}: {e}"),
                });
                return;
            }
        };
        let mut last_tick = std::time::Instant::now() - Duration::from_secs(1);
        let mut progress_cb = |done: u64, total: Option<u64>| {
            if last_tick.elapsed() >= Duration::from_millis(80) || Some(done) == total {
                last_tick = std::time::Instant::now();
                send_progress(tx, ctx, label, done, total);
            }
        };
        let res = fetch_file(url, expected_path, &mut f, &mut progress_cb);
        drop(f);
        match res {
            Ok(_) => {}
            Err(FetchError::Cancelled) => {
                let _ = tx.send(EngineMsg::Cancelled);
                return;
            }
            Err(e) => {
                let _ = tx.send(EngineMsg::Failed {
                    message: copy::ERR_DOWNLOAD_INTERRUPTED.into(),
                    details: format!("download {url} failed: {e}"),
                });
                return;
            }
        }
        // Per-file JSON shape validation: instances & equippable-items are JSON arrays (`[`),
        // while bonuses.json is a JSON object (`{`) containing at least one `upgrade.seasonId`.
        let check = fs::read(&staged_file)
            .map_err(|e| e.to_string())
            .and_then(|b| match shape {
                RaidbotsJsonShape::Array => {
                    let trimmed = b
                        .iter()
                        .position(|c| !c.is_ascii_whitespace())
                        .map(|i| b[i])
                        .unwrap_or(0);
                    if trimmed != b'[' {
                        return Err(format!("{fname} is not a JSON array"));
                    }
                    serde_json::from_slice::<serde::de::IgnoredAny>(&b)
                        .map(|_| ())
                        .map_err(|e| format!("invalid JSON in {fname}: {e}"))
                }
                RaidbotsJsonShape::BonusesObject => {
                    engine::weekly_plan::validate_bonuses_json_bytes(&b).map(|_| ())
                }
            });
        if let Err(e) = check {
            let _ = tx.send(EngineMsg::Failed {
                message: copy::ERR_DOWNLOAD_INTERRUPTED.into(),
                details: e,
            });
            return;
        }
        batch_ops.push(BatchOp::ReplaceFile {
            src: staged_file,
            dst: rb_dir.join(fname),
        });
    }
    if cancel.load(Ordering::Relaxed) {
        let _ = tx.send(EngineMsg::Cancelled);
        return;
    }
    if let Err(e) = commit_batch(&batch_ops) {
        let _ = tx.send(EngineMsg::Failed {
            message: copy::ERR_DOWNLOAD_INTERRUPTED.into(),
            details: e,
        });
        return;
    }
    let _ = tx.send(EngineMsg::DownloadDone {
        raidbots_date: ymd(SystemTime::now()),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    #[test]
    fn windows_simc_candidates_follow_exact_order_and_exclude_downloads() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_win_cand_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let home = base.join("UserHome");
        let lad = base.join("LocalAppData");
        let downloads = home.join("Downloads");

        let dl_dir = downloads.join("simc-1210-win64");
        fs::create_dir_all(&dl_dir).unwrap();
        fs::write(dl_dir.join("simc.exe"), b"untrusted-download").unwrap();

        let custom = base.join("CustomSimc").join("simc.exe");
        let path_dir = base.join("PathBin");
        let env = ScanEnv {
            custom_path: Some(custom.clone()),
            path_dirs: vec![path_dir.clone()],
            local_app_data: Some(lad.clone()),
            user_home: Some(home.clone()),
        };
        let cands = windows_simc_candidates(&env);

        let expected = vec![
            custom,
            path_dir.join("simc.exe"),
            lad.join("Programs")
                .join("SimulationCraft")
                .join("simc.exe"),
            PathBuf::from(r"C:\Program Files\SimulationCraft\simc.exe"),
            PathBuf::from(r"C:\Program Files (x86)\SimulationCraft\simc.exe"),
            PathBuf::from(r"C:\SimulationCraft\simc.exe"),
            home.join("SimulationCraft").join("simc.exe"),
            lad.join("NemSimCoach").join("simc").join("simc.exe"),
        ];
        assert_eq!(cands, expected);
        assert!(
            cands.iter().all(|p| !p
                .to_string_lossy()
                .to_ascii_lowercase()
                .contains("downloads")),
            "Windows discovery candidates must never include Downloads paths: {cands:?}"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn macos_simc_candidates_follow_exact_order_and_exclude_downloads() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_mac_cand_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let home = base.join("MacHome");
        let downloads = home.join("Downloads");

        let dl_bundle = downloads
            .join("SimulationCraft.app")
            .join("Contents")
            .join("MacOS");
        let dl_sub = downloads.join("simc-1210-macos");
        fs::create_dir_all(&dl_bundle).unwrap();
        fs::create_dir_all(&dl_sub).unwrap();
        fs::write(dl_bundle.join("simc"), b"untrusted-bundle").unwrap();
        fs::write(dl_sub.join("simc"), b"untrusted-direct").unwrap();

        let custom = base.join("CustomMac").join("simc");
        let path_dir = base.join("MacPathBin");
        let env = ScanEnv {
            custom_path: Some(custom.clone()),
            path_dirs: vec![path_dir.clone()],
            local_app_data: None,
            user_home: Some(home.clone()),
        };
        let cands = macos_simc_candidates(&env);

        let expected = vec![
            custom,
            path_dir.join("simc"),
            PathBuf::from("/Applications/SimulationCraft.app/Contents/MacOS/simc"),
            home.join("Applications")
                .join("SimulationCraft.app")
                .join("Contents")
                .join("MacOS")
                .join("simc"),
            PathBuf::from("/opt/homebrew/bin/simc"),
            PathBuf::from("/usr/local/bin/simc"),
        ];
        assert_eq!(cands, expected);
        assert!(
            cands.iter().all(|p| !p
                .to_string_lossy()
                .to_ascii_lowercase()
                .contains("downloads")),
            "macOS discovery candidates must never include Downloads paths: {cands:?}"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn startup_passive_discovery_never_executes_untrusted_candidates_and_trusts_saved_path() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_startup_trust_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let path_dir = base.join("PathBin");
        let app_data = base.join("AppData");
        fs::create_dir_all(&path_dir).unwrap();
        fs::create_dir_all(&app_data).unwrap();

        let bin_name = if cfg!(windows) { "simc.exe" } else { "simc" };
        let candidate_bin = path_dir.join(bin_name);
        fs::write(&candidate_bin, b"not-even-an-executable").unwrap();

        let cancel = AtomicBool::new(false);

        // 1. No saved trusted path: startup discovery checks existence ONLY and NEVER executes.
        let passive_env = ScanEnv {
            custom_path: None,
            path_dirs: vec![path_dir.clone()],
            local_app_data: None,
            user_home: Some(base.clone()),
        };
        let mut exec_count = 0usize;
        let outcome = startup_simc_check_with(&passive_env, &cancel, |_| {
            exec_count += 1;
            panic!("startup passive discovery must never execute untrusted candidate binaries");
        })
        .unwrap();
        assert_eq!(exec_count, 0);
        assert_eq!(
            outcome,
            StartupSimcOutcome::UnverifiedCandidate(candidate_bin.clone())
        );

        // 2. After explicit user confirmation, persisting the verified path in settings.json
        // allows subsequent launches to verify THAT saved path automatically.
        let settings = AppSettings {
            custom_simc_path: Some(candidate_bin.clone()),
            simc_version_banner: Some("SimulationCraft 1210-01".into()),
            raidbots_date: None,
            setup_banner_dismissed: false,
        };
        settings.save(&app_data).unwrap();
        let reloaded = AppSettings::load(&app_data);
        assert_eq!(reloaded.custom_simc_path, Some(candidate_bin.clone()));

        let trusted_env = ScanEnv {
            custom_path: reloaded.custom_simc_path,
            path_dirs: vec![path_dir],
            local_app_data: None,
            user_home: Some(base.clone()),
        };
        let mut verified_paths = Vec::new();
        let trusted_outcome = startup_simc_check_with(&trusted_env, &cancel, |p| {
            verified_paths.push(p.to_path_buf());
            Ok("SimulationCraft 1210-01 for World of Warcraft 12.1.0 Live".into())
        })
        .unwrap();
        assert_eq!(verified_paths, vec![candidate_bin.clone()]);
        assert_eq!(
            trusted_outcome,
            StartupSimcOutcome::Verified(DetectedSimc {
                path: candidate_bin,
                banner: "SimulationCraft 1210-01 for World of Warcraft 12.1.0 Live".into(),
                version: Some("1210-01".into()),
                is_custom: true,
            })
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn resolve_simc_path_normalizes_macos_app_bundle_and_directories() {
        let base =
            std::env::temp_dir().join(format!("nem_sim_coach_resolve_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);

        // 1. macOS SimulationCraft.app bundle directory -> Contents/MacOS/simc
        let bundle = base.join("Applications").join("SimulationCraft.app");
        let bundle_bin = bundle.join("Contents").join("MacOS").join("simc");
        fs::create_dir_all(bundle_bin.parent().unwrap()).unwrap();
        fs::write(&bundle_bin, b"SIMC_MAC").unwrap();

        assert_eq!(
            resolve_simc_path_for_os(&bundle, "macos"),
            Some(bundle_bin.clone())
        );
        assert_eq!(
            resolve_simc_path_for_os(bundle.parent().unwrap(), "macos"),
            Some(bundle_bin.clone())
        );
        assert_eq!(
            resolve_simc_path_for_os(&bundle_bin, "macos"),
            Some(bundle_bin.clone())
        );

        // 2. Windows directory containing simc.exe
        let win_dir = base.join("WinSimc");
        let win_bin = win_dir.join("simc.exe");
        fs::create_dir_all(&win_dir).unwrap();
        fs::write(&win_bin, b"SIMC_WIN").unwrap();
        assert_eq!(
            resolve_simc_path_for_os(&win_dir, "windows"),
            Some(win_bin.clone())
        );
        assert_eq!(resolve_simc_path_for_os(&win_bin, "windows"), Some(win_bin));

        // 3. Empty or missing directory returns None
        let empty_dir = base.join("Empty");
        fs::create_dir_all(&empty_dir).unwrap();
        assert_eq!(resolve_simc_path_for_os(&empty_dir, "macos"), None);
        assert_eq!(
            resolve_simc_path_for_os(&base.join("Missing"), "windows"),
            None
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn settings_roundtrip_and_backward_compatibility() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_settings_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        // Missing file yields defaults.
        assert_eq!(AppSettings::load(&base), AppSettings::default());

        // Legacy JSON with retired fields deserializes cleanly via #[serde(default)].
        fs::write(
            AppSettings::path(&base),
            r#"{"setup_banner_dismissed": true, "simc_build": "2026-10-23", "simc_filename": "old.7z"}"#,
        )
        .unwrap();
        let partial = AppSettings::load(&base);
        assert!(partial.setup_banner_dismissed);
        assert!(partial.custom_simc_path.is_none());

        // Full round-trip via atomic write.
        let s = AppSettings {
            custom_simc_path: Some(PathBuf::from("/opt/simc/simc")),
            simc_version_banner: Some("SimulationCraft 1210-01".into()),
            raidbots_date: Some("2026-12-17".into()),
            setup_banner_dismissed: true,
        };
        s.save(&base).unwrap();
        assert_eq!(AppSettings::load(&base), s);

        // Atomic overwrite preserves valid content.
        let dst = base.join("atomic.dat");
        write_atomic_bytes(&dst, b"first").unwrap();
        write_atomic_bytes(&dst, b"second").unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"second");

        // Raidbots data readiness requires both files
        assert!(!probe_raidbots_data(&base).0);
        let rb = base.join("shared").join("raidbots");
        write_atomic_bytes(&rb.join("rb_instances.json"), b"[]").unwrap();
        assert!(!probe_raidbots_data(&base).0);
        write_atomic_bytes(&rb.join("rb_equippable-items.json"), b"[]").unwrap();
        let (ready, date) = probe_raidbots_data(&base);
        assert!(ready);
        assert!(date.is_some());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn version_extraction_and_verbatim_strings_match_spec() {
        assert_eq!(
            extract_simc_version(
                "SimulationCraft 1210-01 for World of Warcraft 12.1.0 Live (git build 73a372b)"
            ),
            Some("1210-01".into())
        );
        assert_eq!(extract_simc_version("SimulationCraft"), None);

        assert_eq!(SimcState::NotFound.pill_text(), "Not found");
        assert_eq!(SimcState::Checking.pill_text(), "Checking…");
        assert_eq!(
            SimcState::Unverified {
                path: PathBuf::from("simc"),
            }
            .pill_text(),
            "Found (unverified)"
        );
        assert_eq!(
            SimcState::Ready {
                version: Some("1210-01".into()),
                path: PathBuf::from("simc"),
                is_custom: false,
            }
            .pill_text(),
            "Ready (1210-01)"
        );
        assert_eq!(DataState::NotInstalled.pill_text(), "Not installed");
        assert_eq!(DataState::Downloading.pill_text(), "Downloading…");
        assert_eq!(DataState::Ready(None).pill_text(), "Ready");

        assert_eq!(copy::SETUP_HEADLINE, "Set up SimulationCraft & item data");
        assert_eq!(copy::BTN_GET_SIMC, "Get SimulationCraft");
        assert_eq!(copy::BTN_RESCAN_SIMC, "Re-scan");
        assert_eq!(copy::BTN_BROWSE_SIMC, "Browse local simc…");
        assert_eq!(copy::BTN_RESET_SIMC, "Reset");
        assert_eq!(copy::BTN_DOWNLOAD_RAIDBOTS_DATA, "Download Raidbots Data");
        assert_eq!(copy::BTN_REFRESH_DATA, "Refresh item data");
        assert_eq!(
            copy::ATTRIBUTION_NOTE,
            "Raidbots item data and reports download directly over HTTPS. SimulationCraft (GPL-3.0) installs from official simulationcraft.org and is auto-detected locally."
        );
        assert_eq!(
            SIMC_DOWNLOAD_PAGE_URL,
            "https://www.simulationcraft.org/download.html"
        );
        assert_eq!(copy::TAB_LOCAL_SIM, "Run Local Sim");
        assert_eq!(copy::TAB_IMPORT_RAIDBOTS, "Import Raidbots Report");
        assert_eq!(
            copy::SIMC_PLACEHOLDER,
            "Paste output from the in-game /simc addon…"
        );
        assert_eq!(copy::BTN_PASTE_CLIPBOARD, "Paste from Clipboard");
        assert_eq!(copy::BTN_RUN_LOCAL_SIM, "Run Local Sim");
        assert_eq!(copy::BTN_CANCEL, "Cancel");
        assert_eq!(
            copy::RAIDBOTS_URL_PLACEHOLDER,
            "https://www.raidbots.com/simbot/report/..."
        );
        assert_eq!(copy::BTN_IMPORT_REPORT, "Import Report");
        assert_eq!(copy::BTN_OPEN_LOCAL_JSON, "Open local JSON…");
        assert_eq!(copy::ERR_CANCELLED, "Sim cancelled.");
    }

    #[test]
    fn verify_command_enforces_timeout_and_output_cap() {
        // 1. Timeout kills hanging process well before its sleep finishes
        let mut hang = if cfg!(windows) {
            let mut c = Command::new("ping");
            c.args(["-n", "10", "127.0.0.1"]);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                c.creation_flags(CREATE_NO_WINDOW);
            }
            c
        } else {
            let mut c = Command::new("sleep");
            c.arg("10");
            c
        };
        let t0 = std::time::Instant::now();
        let err = run_command_bounded(&mut hang, Duration::from_millis(250), 4096).unwrap_err();
        assert!(err.contains("timed out"), "unexpected error: {err}");
        assert!(t0.elapsed() < Duration::from_secs(4));

        // 2. Output byte cap rejects excessively noisy process
        let mut noisy = if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.args([
                "/C",
                "for /L %i in (1,1,200) do @echo 0123456789abcdef0123456789abcdef",
            ]);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                c.creation_flags(CREATE_NO_WINDOW);
            }
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", "head -c 4096 /dev/zero | tr '\\0' 'A'"]);
            c
        };
        let cap_err = run_command_bounded(&mut noisy, Duration::from_secs(5), 128).unwrap_err();
        assert!(
            cap_err.contains("exceeded"),
            "expected output cap error, got: {cap_err}"
        );
    }

    #[test]
    fn aggregate_pipe_cap_enforces_combined_stdout_and_stderr_limit() {
        // 1. Combined stdout + stderr exceeds limit even when each stream alone is below limit.
        let mut both = if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.args([
                "/C",
                "echo 01234567890123456789012345678901234567890123456789012345678901234567890123456789& echo 01234567890123456789012345678901234567890123456789012345678901234567890123456789 1>&2",
            ]);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                c.creation_flags(CREATE_NO_WINDOW);
            }
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", "printf '%080d' 0; printf '%080d' 0 >&2"]);
            c
        };
        let err = run_command_bounded(&mut both, Duration::from_secs(5), 120).unwrap_err();
        assert!(
            err.contains("exceeded"),
            "expected aggregate output cap error, got: {err}"
        );

        // 2. Direct concurrent pipe readers never store more than the shared 64 KiB aggregate cap.
        let limit = VERIFY_SIMC_MAX_OUTPUT_BYTES;
        let total_bytes = Arc::new(AtomicUsize::new(0));
        let exceeded = Arc::new(AtomicBool::new(false));
        let (tx1, rx1) = channel();
        let (tx2, rx2) = channel();
        read_pipe_bounded(
            io::Cursor::new(vec![b'A'; 48 * 1024]),
            limit,
            total_bytes.clone(),
            exceeded.clone(),
            tx1,
        );
        read_pipe_bounded(
            io::Cursor::new(vec![b'B'; 48 * 1024]),
            limit,
            total_bytes.clone(),
            exceeded.clone(),
            tx2,
        );
        let b1 = rx1.recv_timeout(Duration::from_secs(2)).unwrap();
        let b2 = rx2.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(exceeded.load(Ordering::Acquire));
        assert!(
            b1.len() + b2.len() <= limit,
            "combined output {} exceeded aggregate cap {limit}",
            b1.len() + b2.len()
        );
    }

    #[test]
    fn pipe_drain_respects_wall_clock_deadline_when_writer_stays_open() {
        struct SlowPipeReader {
            hold: Duration,
        }
        impl Read for SlowPipeReader {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                std::thread::sleep(self.hold);
                Ok(0)
            }
        }

        let timeout = Duration::from_millis(200);
        let deadline = Instant::now() + timeout;
        let total_bytes = Arc::new(AtomicUsize::new(0));
        let exceeded = Arc::new(AtomicBool::new(false));
        let (tx, rx) = channel();
        read_pipe_bounded(
            SlowPipeReader {
                hold: Duration::from_secs(5),
            },
            VERIFY_SIMC_MAX_OUTPUT_BYTES,
            total_bytes,
            exceeded,
            tx,
        );

        let t0 = Instant::now();
        let err = collect_pipe_with_deadline(Some(rx), deadline, timeout).unwrap_err();
        let elapsed = t0.elapsed();
        assert!(err.contains("timed out"), "unexpected error: {err}");
        assert!(
            elapsed < Duration::from_secs(1),
            "pipe drain hung past deadline: {elapsed:?}"
        );
    }

    #[test]
    fn b1_verify_simc_handles_missing_directory_nonzero_exit_empty_stdout_and_stderr_banner() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_b1_verify_simc_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        // Missing path & directory path both fail cleanly.
        assert!(verify_simc_binary(&base.join("does_not_exist.exe")).is_err());
        assert!(verify_simc_binary(&base).is_err());

        // Non-zero exit, empty output, and banner printed to stderr while stdout has warning text.
        #[cfg(windows)]
        {
            let fail_bat = base.join("fail_simc.cmd");
            fs::write(&fail_bat, "@echo off\r\nexit /b 40\r\n").unwrap();
            assert!(verify_simc_binary(&fail_bat).is_err());

            let empty_bat = base.join("empty_simc.cmd");
            fs::write(&empty_bat, "@echo off\r\nexit /b 0\r\n").unwrap();
            assert!(verify_simc_binary(&empty_bat).is_err());

            let stderr_banner = base.join("stderr_banner.cmd");
            fs::write(
                &stderr_banner,
                "@echo off\r\necho warning: init\r\necho SimulationCraft 1210-01 for WoW 1>&2\r\nexit /b 0\r\n",
            )
            .unwrap();
            let banner = verify_simc_binary(&stderr_banner)
                .expect("banner on stderr must be recognized even when stdout is non-empty");
            assert!(banner.contains("SimulationCraft 1210-01"));
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn b1_settings_load_recovers_from_empty_corrupt_truncated_invalid_utf8_and_wrong_types() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_b1_settings_corrupt_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let path = AppSettings::path(&base);

        for payload in [
            b"".as_slice(),
            b"{",
            b"{\"custom_simc_path\": 12345}",
            b"{\"setup_banner_dismissed\": \"yes\"}",
            b"\xFF\xFE\x00\x80",
            b"null",
        ] {
            fs::write(&path, payload).unwrap();
            assert_eq!(AppSettings::load(&base), AppSettings::default());
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn f3b_raidbots_install_rolls_back_first_file_when_second_replace_fails() {
        use std::io::Write;

        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_f3b_rb_rollback_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let rb_dir = base.join("shared").join("raidbots");
        fs::create_dir_all(&rb_dir).unwrap();

        // Pre-existing valid rb_instances.json, plus an obstructing directory at
        // rb_equippable-items.json so the second commit_batch replace fails after the first succeeds.
        let inst_dst = rb_dir.join("rb_instances.json");
        let eq_dst = rb_dir.join("rb_equippable-items.json");
        fs::write(&inst_dst, b"[{\"id\":1,\"name\":\"OldInstance\"}]").unwrap();
        fs::create_dir_all(eq_dst.join("blocker")).unwrap();

        let cancel = AtomicBool::new(false);
        let (tx, rx) = channel();
        let ctx = eframe::egui::Context::default();
        run_raidbots_data_download_with(
            &base,
            &cancel,
            &tx,
            &ctx,
            |_url, expected_path, writer, on_progress| {
                let payload: &[u8] = if expected_path == RAIDBOTS_INSTANCES_PATH {
                    b"[{\"id\":2,\"name\":\"NewInstance\"}]"
                } else if expected_path == RAIDBOTS_BONUSES_PATH {
                    b"{\"12841\":{\"id\":12841,\"upgrade\":{\"seasonId\":37,\"group\":617,\"level\":1,\"max\":6,\"name\":\"Hero\"}}}"
                } else {
                    b"[{\"id\":100,\"name\":\"NewItem\"}]"
                };
                writer
                    .write_all(payload)
                    .map_err(|e| FetchError::Io(e.to_string()))?;
                on_progress(payload.len() as u64, Some(payload.len() as u64));
                Ok(payload.len() as u64)
            },
        );

        let mut failed = false;
        while let Ok(msg) = rx.try_recv() {
            if matches!(msg, EngineMsg::Failed { .. }) {
                failed = true;
            }
        }
        assert!(
            failed,
            "Raidbots install must emit EngineMsg::Failed when second file replace fails"
        );
        assert_eq!(
            fs::read(&inst_dst).unwrap(),
            b"[{\"id\":1,\"name\":\"OldInstance\"}]",
            "transactional commit_batch must roll back rb_instances.json when rb_equippable-items.json install fails"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn wp_f2_raidbots_download_validates_object_shaped_bonuses_and_rejects_array() {
        use std::io::Write;

        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_wp_f2_bonuses_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let root = base.as_path();
        assert!(!probe_raidbots_bonuses(root));

        let valid_bonuses = br#"{"12841":{"id":12841,"upgrade":{"seasonId":37,"group":617,"level":1,"max":6,"name":"Hero"}}}"#;

        // 1. Valid array + array + object-with-seasonId commits all 3 files atomically.
        let cancel = AtomicBool::new(false);
        let (tx, rx) = channel();
        let ctx = eframe::egui::Context::default();
        run_raidbots_data_download_with(
            root,
            &cancel,
            &tx,
            &ctx,
            |_url, expected_path, writer, on_progress| {
                let payload: &[u8] = match expected_path {
                    RAIDBOTS_INSTANCES_PATH => b"[{\"id\":-1,\"name\":\"M+\"}]",
                    RAIDBOTS_EQUIPPABLE_PATH => b"[{\"id\":251001,\"name\":\"Helm\"}]",
                    RAIDBOTS_BONUSES_PATH => valid_bonuses,
                    other => panic!("unexpected path: {other}"),
                };
                writer
                    .write_all(payload)
                    .map_err(|e| FetchError::Io(e.to_string()))?;
                on_progress(payload.len() as u64, Some(payload.len() as u64));
                Ok(payload.len() as u64)
            },
        );
        let mut done = false;
        while let Ok(msg) = rx.try_recv() {
            if matches!(msg, EngineMsg::DownloadDone { .. }) {
                done = true;
            }
        }
        assert!(done, "object-shaped rb_bonuses.json download must succeed");
        assert!(probe_raidbots_data(root).0);
        assert!(probe_raidbots_bonuses(root));

        // 2. Array-shaped bonuses.json must fail and leave existing valid rb_bonuses.json untouched.
        let (tx2, rx2) = channel();
        run_raidbots_data_download_with(
            root,
            &cancel,
            &tx2,
            &ctx,
            |_url, expected_path, writer, on_progress| {
                let payload: &[u8] = match expected_path {
                    RAIDBOTS_INSTANCES_PATH => b"[{\"id\":-1,\"name\":\"M+2\"}]",
                    RAIDBOTS_EQUIPPABLE_PATH => b"[{\"id\":251002,\"name\":\"Helm2\"}]",
                    RAIDBOTS_BONUSES_PATH => b"[{\"id\":12841}]",
                    other => panic!("unexpected path: {other}"),
                };
                writer
                    .write_all(payload)
                    .map_err(|e| FetchError::Io(e.to_string()))?;
                on_progress(payload.len() as u64, Some(payload.len() as u64));
                Ok(payload.len() as u64)
            },
        );
        let mut failed_msg = None;
        while let Ok(msg) = rx2.try_recv() {
            if let EngineMsg::Failed { details, .. } = msg {
                failed_msg = Some(details);
            }
        }
        assert!(
            failed_msg.is_some(),
            "array-shaped rb_bonuses.json must fail validation"
        );
        assert_eq!(
            fs::read(root.join("shared").join("raidbots").join("rb_bonuses.json")).unwrap(),
            valid_bonuses,
            "failed validation must leave prior rb_bonuses.json intact"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn wp_n2_wp_n3_weekly_plan_store_roundtrip_unknown_version_and_corrupt_overwrite() {
        use engine::weekly_plan::{CharacterWeeklyState, MistcrestBalances, WeeklyPlanStore};

        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_wp_store_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let store_path = weekly_plan_store_path(&base);
        let corrupt_path = base.join("weekly_plan.json.corrupt");

        // 1. Missing file -> default version 1, zero warning.
        let (st0, warn0) = load_weekly_plan_store_at(&store_path);
        assert_eq!(st0.version, 1);
        assert!(warn0.is_none());

        // 2. Atomic save + reload round-trip.
        let mut st1 = WeeklyPlanStore::default();
        st1.characters.insert(
            "rogue/subtlety_nemreaper".into(),
            CharacterWeeklyState {
                mistcrests_override: Some(MistcrestBalances {
                    hero: 140,
                    myth: 60,
                    ..Default::default()
                }),
                loot_spec_override: Some("outlaw".into()),
                manual_vault_text: "# finger=,id=251020,ilevel=334".into(),
            },
        );
        save_weekly_plan_store_at(&store_path, &st1).unwrap();
        let (reloaded, warn1) = load_weekly_plan_store_at(&store_path);
        assert!(warn1.is_none());
        assert_eq!(reloaded, st1);

        // 3. Corrupt JSON -> backs up to .corrupt, resets to version 1 with warning.
        fs::write(&store_path, b"{corrupt_payload_1").unwrap();
        let (rec1, warn_c1) = load_weekly_plan_store_at(&store_path);
        assert_eq!(rec1.version, 1);
        assert!(warn_c1.is_some());
        assert_eq!(fs::read(&corrupt_path).unwrap(), b"{corrupt_payload_1");

        // 4. Unknown version != 1 -> overwrites existing .corrupt cleanly (WP-N2!).
        let bad_ver = br#"{"version":99,"characters":{}}"#;
        fs::write(&store_path, bad_ver).unwrap();
        let (rec2, warn_c2) = load_weekly_plan_store_at(&store_path);
        assert_eq!(rec2.version, 1);
        assert!(warn_c2.as_deref().is_some_and(|w| w.contains("version 99")));
        assert_eq!(fs::read(&corrupt_path).unwrap(), bad_ver);

        let _ = fs::remove_dir_all(&base);
    }
}
