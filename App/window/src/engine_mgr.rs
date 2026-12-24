//! Cross-platform SimulationCraft (`simc`) auto-detector/verifier, strict HTTPS-only Raidbots
//! static data downloader, and persistent settings.
//!
//! Strict MIT & security compliance: SimulationCraft (GPL-3.0) is never bundled in this repository
//! or release archives, and is never downloaded by this app. Users install SimulationCraft directly
//! from official `https://www.simulationcraft.org/download.html`, and Nem Sim Coach auto-detects or
//! browses to the local `simc` executable and runs it strictly as an external subprocess.
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel, sync_channel};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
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

    pub const ERR_INVALID_SIMC: &str = "That doesn't look like valid /simc output. Type /simc in WoW, copy the full text, and paste it here.";
    pub const ERR_MISSING_SIMC: &str = "SimulationCraft wasn't found. Click Get SimulationCraft to install it, then Re-scan, or choose Browse local simc…";
    pub const ERR_INVALID_RAIDBOTS_URL: &str = "Couldn't load that Raidbots report. Check that the link is a public raidbots.com/simbot/report/ URL and try again.";
    pub const ERR_INVALID_LOCAL_JSON: &str = "Couldn't read that file as SimulationCraft json2 output. Pick a valid .json report from SimulationCraft or Raidbots.";
    pub const ERR_DOWNLOAD_INTERRUPTED: &str = "Download was interrupted. Check your connection and click Download Raidbots Data to retry.";
    pub const ERR_CANCELLED: &str = "Sim cancelled.";
    pub const ERR_SIM_PROCESS: &str = "SimulationCraft exited with an error. Check the log details below and verify your /simc text.";
}

/// Official SimulationCraft download page opened in the user's default browser.
pub const SIMC_DOWNLOAD_PAGE_URL: &str = "https://www.simulationcraft.org/download.html";

pub const RAIDBOTS_EQUIPPABLE_PATH: &str = "/static/data/live/equippable-items.json";
pub const RAIDBOTS_INSTANCES_PATH: &str = "/static/data/live/instances.json";
pub const RAIDBOTS_EQUIPPABLE_URL: &str =
    "https://www.raidbots.com/static/data/live/equippable-items.json";
pub const RAIDBOTS_INSTANCES_URL: &str =
    "https://www.raidbots.com/static/data/live/instances.json";

/// Hard deadline for verifying a SimulationCraft binary via `simc display_build=1`.
pub const VERIFY_SIMC_TIMEOUT: Duration = Duration::from_secs(5);
/// Hard aggregate stdout+stderr byte cap when verifying a SimulationCraft binary.
pub const VERIFY_SIMC_MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// 100 MB cap for Raidbots static JSONs (live equippable-items.json is ~53.4 MB).
pub const MAX_RAIDBOTS_STATIC_BYTES: u64 = 100 * 1024 * 1024;
/// 50 MB cap for Raidbots report `data.json` and local JSON imports.
pub const MAX_RAIDBOTS_REPORT_BYTES: u64 = 50 * 1024 * 1024;

const MAX_REDIRECTS: usize = 5;
const USER_AGENT: &str = "NemSimCoach/0.2";

#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static RUSTLS_INIT: Once = Once::new();

pub fn ensure_rustls_provider() {
    RUSTLS_INIT.call_once(|| {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Opens the hardcoded official SimulationCraft download page (`https://www.simulationcraft.org/download.html`)
/// in the user's default browser without ever passing arbitrary user-controlled URLs to the shell.
pub fn open_simc_download_page() -> Result<(), String> {
    const URL: &str = SIMC_DOWNLOAD_PAGE_URL;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        Command::new("cmd")
            .args(["/C", "start", "", URL])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(URL)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("xdg-open")
            .arg(URL)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    Ok(())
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

pub fn raidbots_data_ready(root: &Path) -> bool {
    let dir = root.join("shared").join("raidbots");
    dir.join("rb_equippable-items.json").is_file() && dir.join("rb_instances.json").is_file()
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
        let resolved = resolve_simc_path_for_os(custom, "windows").unwrap_or_else(|| custom.clone());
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
            lad.join("Programs").join("SimulationCraft").join("simc.exe"),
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
            let resolved =
                resolve_simc_path_for_os(custom, std::env::consts::OS).unwrap_or_else(|| custom.clone());
            push_unique(&mut out, &mut seen, resolved, false);
        }
        for dir in &env.path_dirs {
            if !dir.as_os_str().is_empty() {
                push_unique(&mut out, &mut seen, dir.join("simc"), false);
            }
        }
        push_unique(&mut out, &mut seen, PathBuf::from("/usr/local/bin/simc"), false);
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
pub fn discover_simc_candidate_passive(env: &ScanEnv, cancel: &AtomicBool) -> Result<Option<PathBuf>, String> {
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
pub fn startup_simc_check(env: &ScanEnv, cancel: &AtomicBool) -> Result<StartupSimcOutcome, String> {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostPolicy<'a> {
    /// Strict HTTPS-only for `www.raidbots.com` and `raidbots.com` across the exact Raidbots
    /// endpoint allowlist (static JSONs and `/simbot/report/<Alnum10..64>/data.json`), with no
    /// query string or fragment.
    #[cfg_attr(not(test), allow(dead_code))]
    StrictRaidbotsHttps,
    /// Strict HTTPS-only for `www.raidbots.com` / `raidbots.com` pinned to one exact allowlisted
    /// static JSON endpoint path, with no query string or fragment.
    RaidbotsStatic(&'static str),
    /// Strict HTTPS-only for `www.raidbots.com` / `raidbots.com` pinned to one exact report
    /// `/simbot/report/<id>/data.json` endpoint, with no query string or fragment.
    RaidbotsReport(&'a str),
}

/// Returns true iff `id` is a valid Raidbots report ID (10..=64 ASCII alphanumeric chars).
pub fn is_valid_raidbots_report_id(id: &str) -> bool {
    (10..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Returns true iff `path` is one of the exact allowlisted Raidbots endpoints.
pub fn is_allowed_raidbots_path(path: &str) -> bool {
    if path == RAIDBOTS_EQUIPPABLE_PATH || path == RAIDBOTS_INSTANCES_PATH {
        return true;
    }
    if let Some(rest) = path.strip_prefix("/simbot/report/")
        && let Some(id) = rest.strip_suffix("/data.json")
    {
        return is_valid_raidbots_report_id(id);
    }
    false
}

/// Validates a URL against the strict HTTPS-only host, scheme, port, userinfo, endpoint, and
/// traversal allowlist. Zero non-HTTPS URLs are ever permitted.
pub fn validate_download_url(raw: &str, policy: HostPolicy<'_>) -> Result<Url, String> {
    let trimmed = raw.trim();
    if trimmed.chars().any(|c| c.is_control()) {
        return Err("URL contains control characters".into());
    }
    let lower_raw = trimmed.to_ascii_lowercase();
    if trimmed.contains("..")
        || trimmed.contains('\\')
        || lower_raw.contains("%2e%2e")
        || lower_raw.contains("%5c")
        || lower_raw.contains("%00")
    {
        return Err("URL path traversal is not allowed".into());
    }
    let url = Url::parse(trimmed).map_err(|e| format!("invalid URL: {e}"))?;
    if url.scheme() != "https" {
        return Err("only HTTPS URLs are allowed".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("URL userinfo is not allowed".into());
    }
    if url.port().is_some() {
        return Err("non-default URL ports are not allowed".into());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "URL has no host".to_string())?
        .to_ascii_lowercase();
    if matches!(url.host(), Some(url::Host::Ipv4(_) | url::Host::Ipv6(_))) {
        return Err("IP literal hosts are not allowed".into());
    }
    let path = url.path();
    let lower_path = path.to_ascii_lowercase();
    if path.contains('\\')
        || path.split('/').any(|seg| seg == "..")
        || lower_path.contains("%2e%2e")
        || lower_path.contains("%5c")
        || lower_path.contains("%00")
    {
        return Err("URL path traversal is not allowed".into());
    }
    if host != "www.raidbots.com" && host != "raidbots.com" {
        return Err(format!("host '{host}' is not in Raidbots allowlist"));
    }
    if url.query().is_some() {
        return Err("Raidbots URLs must not contain a query string".into());
    }
    if url.fragment().is_some() {
        return Err("Raidbots URLs must not contain a fragment".into());
    }
    match policy {
        HostPolicy::StrictRaidbotsHttps => {
            if !is_allowed_raidbots_path(path) {
                return Err(format!("Raidbots path '{path}' is not in endpoint allowlist"));
            }
            Ok(url)
        }
        HostPolicy::RaidbotsStatic(expected_path) => {
            if expected_path != RAIDBOTS_EQUIPPABLE_PATH && expected_path != RAIDBOTS_INSTANCES_PATH
            {
                return Err("unknown Raidbots static endpoint policy".into());
            }
            if path != expected_path {
                return Err(format!(
                    "Raidbots static path '{path}' does not match expected '{expected_path}'"
                ));
            }
            Ok(url)
        }
        HostPolicy::RaidbotsReport(report_id) => {
            if !is_valid_raidbots_report_id(report_id) {
                return Err("invalid Raidbots report ID policy".into());
            }
            let expected = format!("/simbot/report/{report_id}/data.json");
            if path != expected {
                return Err(format!(
                    "Raidbots report path '{path}' does not match expected '{expected}'"
                ));
            }
            Ok(url)
        }
    }
}

/// Resolves and validates a redirect `Location` header against `policy`.
pub fn validate_redirect_hop(
    current: &Url,
    location: &str,
    policy: HostPolicy<'_>,
) -> Result<Url, String> {
    let loc = location.trim();
    if loc.is_empty() || loc.chars().any(|c| c.is_control()) {
        return Err("invalid redirect Location header".into());
    }
    let next = current
        .join(loc)
        .map_err(|e| format!("invalid redirect URL: {e}"))?;
    validate_download_url(next.as_str(), policy)
}

pub const HTTP_OVERALL_TIMEOUT: Duration = Duration::from_secs(120);

/// Builds a pure-Rust TLS `ureq::Agent` with full WebPKI certificate verification and zero auto-redirects.
/// Preserves a full 30 s response-header wait (`timeout_recv_response`) without capping per-read
/// waits on initial headers; body streaming handles prompt cancellation separately.
pub fn build_http_agent() -> ureq::Agent {
    ensure_rustls_provider();
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .root_certs(ureq::tls::RootCerts::WebPki)
        .build();
    let config = ureq::Agent::config_builder()
        .tls_config(tls)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_resolve(Some(Duration::from_secs(10)))
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_recv_body(Some(HTTP_OVERALL_TIMEOUT))
        .build();
    ureq::Agent::new_with_config(config)
}

#[derive(Debug)]
pub enum FetchError {
    Cancelled,
    Transport(String),
    HttpStatus(u16, String),
    Policy(String),
    TooLarge(u64),
    Io(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::Cancelled => write!(f, "cancelled"),
            FetchError::Transport(s) => write!(f, "{s}"),
            FetchError::HttpStatus(code, s) => write!(f, "HTTP {code}: {s}"),
            FetchError::Policy(s) => write!(f, "{s}"),
            FetchError::TooLarge(limit) => write!(f, "response exceeded size cap ({limit} bytes)"),
            FetchError::Io(s) => write!(f, "{s}"),
        }
    }
}

#[cfg(test)]
std::thread_local! {
    static TEST_ACTIVE_STREAM_READERS: std::cell::RefCell<Option<Arc<AtomicUsize>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
struct TestStreamReaderGuard(Option<Arc<AtomicUsize>>);

#[cfg(test)]
impl Drop for TestStreamReaderGuard {
    fn drop(&mut self) {
        if let Some(counter) = self.0.take() {
            counter.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

struct StreamReaderGuard<S: FnOnce()> {
    rx: Option<Receiver<io::Result<Vec<u8>>>>,
    shutdown_io: Option<S>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl<S: FnOnce()> StreamReaderGuard<S> {
    fn finish(mut self, abort_io: bool) {
        drop(self.rx.take());
        let shutdown = self.shutdown_io.take();
        if abort_io && let Some(shutdown) = shutdown {
            shutdown();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl<S: FnOnce()> Drop for StreamReaderGuard<S> {
    fn drop(&mut self) {
        drop(self.rx.take());
        if let Some(shutdown) = self.shutdown_io.take() {
            shutdown();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Streams `reader` into `writer` via a bounded background channel so mid-body stalls wake
/// promptly on `cancel` (<= ~100 ms) without imposing a short per-read timeout on HTTP headers.
/// On any early exit, `shutdown_io` interrupts the underlying socket and the reader thread is
/// joined before returning so neither the thread nor the TCP socket leaks.
#[allow(clippy::too_many_arguments)]
fn stream_reader_cancellable<R, W, F, S>(
    mut reader: R,
    writer: &mut W,
    max_bytes: u64,
    content_len: Option<u64>,
    cancel: &AtomicBool,
    deadline: Instant,
    mut on_progress: F,
    shutdown_io: S,
) -> Result<u64, FetchError>
where
    R: Read + Send + 'static,
    W: Write,
    F: FnMut(u64, Option<u64>),
    S: FnOnce(),
{
    let (tx, rx) = sync_channel::<io::Result<Vec<u8>>>(4);
    #[cfg(test)]
    let test_counter = TEST_ACTIVE_STREAM_READERS.with(|cell| {
        let counter = cell.borrow().clone();
        if let Some(ref c) = counter {
            c.fetch_add(1, Ordering::AcqRel);
        }
        counter
    });
    let handle = std::thread::spawn(move || {
        #[cfg(test)]
        let _test_guard = TestStreamReaderGuard(test_counter);
        let mut buf = [0u8; 64 * 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => {
                    let _ = tx.send(Ok(Vec::new()));
                    break;
                }
                Ok(n) => {
                    if tx.send(Ok(buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                    break;
                }
            }
        }
    });
    let guard = StreamReaderGuard {
        rx: Some(rx),
        shutdown_io: Some(shutdown_io),
        handle: Some(handle),
    };

    let mut total: u64 = 0;
    on_progress(0, content_len);
    loop {
        if cancel.load(Ordering::Relaxed) {
            guard.finish(true);
            return Err(FetchError::Cancelled);
        }
        let now = Instant::now();
        if now >= deadline {
            guard.finish(true);
            return Err(FetchError::Transport("request timed out".into()));
        }
        let wait = Duration::from_millis(100).min(deadline.saturating_duration_since(now));
        let recv_res = guard
            .rx
            .as_ref()
            .expect("reader receiver alive while streaming")
            .recv_timeout(wait);
        match recv_res {
            Ok(Ok(chunk)) => {
                if chunk.is_empty() {
                    break;
                }
                total = total.saturating_add(chunk.len() as u64);
                if total > max_bytes {
                    guard.finish(true);
                    return Err(FetchError::TooLarge(max_bytes));
                }
                writer
                    .write_all(&chunk)
                    .map_err(|e| FetchError::Io(e.to_string()))?;
                on_progress(total, content_len);
            }
            Ok(Err(e)) => {
                guard.finish(true);
                if cancel.load(Ordering::Relaxed) {
                    return Err(FetchError::Cancelled);
                }
                return Err(FetchError::Transport(e.to_string()));
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    guard.finish(false);
    writer.flush().map_err(|e| FetchError::Io(e.to_string()))?;
    Ok(total)
}

fn fetch_to_writer_with_url<W, F, V>(
    agent: &ureq::Agent,
    mut current: Url,
    max_bytes: u64,
    cancel: &AtomicBool,
    writer: &mut W,
    on_progress: F,
    validate_redirect: V,
) -> Result<u64, FetchError>
where
    W: Write,
    F: FnMut(u64, Option<u64>),
    V: Fn(&Url, &str) -> Result<Url, String>,
{
    let req_agent = ureq::Agent::new_with_config(agent.config().clone());
    let deadline = Instant::now() + HTTP_OVERALL_TIMEOUT;
    for hop in 0..=MAX_REDIRECTS {
        if cancel.load(Ordering::Relaxed) {
            return Err(FetchError::Cancelled);
        }
        let resp = match req_agent
            .get(current.as_str())
            .header("User-Agent", USER_AGENT)
            .call()
        {
            Ok(r) => r,
            Err(e) => {
                if cancel.load(Ordering::Relaxed) {
                    return Err(FetchError::Cancelled);
                }
                return Err(FetchError::Transport(e.to_string()));
            }
        };
        let status = resp.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if hop == MAX_REDIRECTS {
                return Err(FetchError::Policy("too many redirects".into()));
            }
            let loc = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| FetchError::Policy("redirect missing Location header".into()))?;
            current = validate_redirect(&current, loc).map_err(FetchError::Policy)?;
            continue;
        }
        if !(200..300).contains(&status) {
            return Err(FetchError::HttpStatus(status, current.to_string()));
        }
        let content_len = resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok());
        if let Some(len) = content_len
            && len > max_bytes
        {
            return Err(FetchError::TooLarge(max_bytes));
        }
        let reader = resp.into_body().into_reader();
        return stream_reader_cancellable(
            reader,
            writer,
            max_bytes,
            content_len,
            cancel,
            deadline,
            on_progress,
            move || req_agent.shutdown(),
        );
    }
    Err(FetchError::Policy("too many redirects".into()))
}

/// Streams an HTTPS URL into `writer` while enforcing allowlist, redirect validation, byte cap, and cancellation.
pub fn fetch_to_writer<W, F>(
    agent: &ureq::Agent,
    initial_url: &str,
    policy: HostPolicy<'_>,
    max_bytes: u64,
    cancel: &AtomicBool,
    writer: &mut W,
    on_progress: F,
) -> Result<u64, FetchError>
where
    W: Write,
    F: FnMut(u64, Option<u64>),
{
    let current = validate_download_url(initial_url, policy).map_err(FetchError::Policy)?;
    fetch_to_writer_with_url(
        agent,
        current,
        max_bytes,
        cancel,
        writer,
        on_progress,
        |cur, loc| validate_redirect_hop(cur, loc, policy),
    )
}

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// RAII temporary directory that always cleans itself up on Drop.
struct StagingDir {
    path: PathBuf,
}

impl StagingDir {
    fn create(parent: &Path, prefix: &str) -> Result<Self, String> {
        fs::create_dir_all(parent).map_err(|e| format!("create parent dir: {e}"))?;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(".{prefix}-{}-{nanos}-{seq:x}", std::process::id()));
        fs::create_dir_all(&path).map_err(|e| format!("create staging dir: {e}"))?;
        Ok(Self { path })
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Atomically replaces `dst` with `src` (both must reside on the same volume/directory).
pub fn atomic_replace_file(src: &Path, dst: &Path) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create target parent: {e}"))?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
        unsafe extern "system" {
            fn MoveFileExW(
                lp_existing_file_name: *const u16,
                lp_new_file_name: *const u16,
                dw_flags: u32,
            ) -> i32;
        }
        let mut src_w: Vec<u16> = src.as_os_str().encode_wide().collect();
        src_w.push(0);
        let mut dst_w: Vec<u16> = dst.as_os_str().encode_wide().collect();
        dst_w.push(0);
        let mut last_err: Option<io::Error> = None;
        for attempt in 0..4u32 {
            // SAFETY: Both pointers are valid null-terminated UTF-16 strings for the call duration.
            let ok = unsafe {
                MoveFileExW(
                    src_w.as_ptr(),
                    dst_w.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            };
            if ok != 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            let transient = matches!(err.raw_os_error(), Some(5 | 32));
            last_err = Some(err);
            if !transient || attempt == 3 {
                break;
            }
            std::thread::sleep(Duration::from_millis(15 * (1u64 << attempt)));
        }
        Err(format!(
            "atomic replace failed: {}",
            last_err.unwrap_or_else(|| io::Error::other("unknown error"))
        ))
    }
    #[cfg(not(windows))]
    {
        fs::rename(src, dst).map_err(|e| format!("atomic replace failed: {e}"))
    }
}

/// Writes to a collision-safe sibling temp file using `write_fn`, fsyncs, and atomically replaces `dst`.
/// On any write or replace error, removes the temp file and leaves any existing `dst` untouched.
pub(crate) fn write_atomic_with<F>(dst: &Path, write_fn: F) -> Result<(), String>
where
    F: FnOnce(&mut File) -> io::Result<()>,
{
    let parent = dst
        .parent()
        .ok_or_else(|| "target path has no parent".to_string())?;
    fs::create_dir_all(parent).map_err(|e| format!("create dir: {e}"))?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".{}.tmp-{}-{nanos}-{seq:x}",
        dst.file_name().and_then(|s| s.to_str()).unwrap_or("file"),
        std::process::id()
    ));
    let write_res = (|| -> io::Result<()> {
        let mut f = File::create(&tmp)?;
        write_fn(&mut f)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("write temp file: {e}"));
    }
    if let Err(e) = atomic_replace_file(&tmp, dst) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Writes `bytes` to a sibling temp file and atomically replaces `dst`.
pub fn write_atomic_bytes(dst: &Path, bytes: &[u8]) -> Result<(), String> {
    write_atomic_with(dst, |f| f.write_all(bytes))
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
        read_pipe_bounded(s, max_output_bytes, total_bytes.clone(), exceeded.clone(), tx);
        rx
    });
    let err_rx = child.stderr.take().map(|s| {
        let (tx, rx) = channel();
        read_pipe_bounded(s, max_output_bytes, total_bytes.clone(), exceeded.clone(), tx);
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
                let sleep_for = Duration::from_millis(10).min(deadline.saturating_duration_since(now));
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
pub fn start_raidbots_data_download(
    root: PathBuf,
    ctx: eframe::egui::Context,
) -> EngineJobHandle {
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
    let agent = build_http_agent();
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
    let files = [
        (
            RAIDBOTS_INSTANCES_URL,
            RAIDBOTS_INSTANCES_PATH,
            "rb_instances.json",
            "Downloading Raidbots instances.json…",
        ),
        (
            RAIDBOTS_EQUIPPABLE_URL,
            RAIDBOTS_EQUIPPABLE_PATH,
            "rb_equippable-items.json",
            "Downloading Raidbots equippable-items.json…",
        ),
    ];
    let mut staged_paths = Vec::new();
    for (url, expected_path, fname, label) in files {
        let staged_file = staging.path.join(fname);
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
        let res = fetch_to_writer(
            &agent,
            url,
            HostPolicy::RaidbotsStatic(expected_path),
            MAX_RAIDBOTS_STATIC_BYTES,
            cancel,
            &mut f,
            |done, total| {
                if last_tick.elapsed() >= Duration::from_millis(80) || Some(done) == total {
                    last_tick = std::time::Instant::now();
                    send_progress(tx, ctx, label, done, total);
                }
            },
        );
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
        // Quick structural check: must start with `[` (JSON array) and be valid JSON.
        let check = fs::read(&staged_file)
            .map_err(|e| e.to_string())
            .and_then(|b| {
                let trimmed = b
                    .iter()
                    .position(|c| !c.is_ascii_whitespace())
                    .map(|i| b[i])
                    .unwrap_or(0);
                if trimmed != b'[' {
                    return Err(format!("{fname} is not a JSON array"));
                }
                serde_json::from_slice::<serde::de::IgnoredAny>(&b)
                    .map_err(|e| format!("invalid JSON in {fname}: {e}"))
            });
        if let Err(e) = check {
            let _ = tx.send(EngineMsg::Failed {
                message: copy::ERR_DOWNLOAD_INTERRUPTED.into(),
                details: e,
            });
            return;
        }
        staged_paths.push((staged_file, rb_dir.join(fname)));
    }
    for (src, dst) in staged_paths {
        if let Err(e) = atomic_replace_file(&src, &dst) {
            let _ = tx.send(EngineMsg::Failed {
                message: copy::ERR_DOWNLOAD_INTERRUPTED.into(),
                details: format!("install {}: {e}", dst.display()),
            });
            return;
        }
    }
    let _ = tx.send(EngineMsg::DownloadDone {
        raidbots_date: crate::app::ymd(SystemTime::now()),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_https_allowlist_rejects_all_http_and_non_raidbots_hosts() {
        // Valid Raidbots HTTPS endpoints
        assert!(
            validate_download_url(RAIDBOTS_EQUIPPABLE_URL, HostPolicy::StrictRaidbotsHttps).is_ok()
        );
        assert!(
            validate_download_url(
                RAIDBOTS_INSTANCES_URL,
                HostPolicy::RaidbotsStatic(RAIDBOTS_INSTANCES_PATH)
            )
            .is_ok()
        );
        assert!(
            validate_download_url(
                "https://raidbots.com/simbot/report/abc1234567/data.json",
                HostPolicy::StrictRaidbotsHttps
            )
            .is_ok()
        );

        // Zero-http:// guarantee: reject HTTP everywhere, including Raidbots and downloads.simulationcraft.org
        for bad_url in [
            "http://www.raidbots.com/static/data/live/instances.json",
            "http://www.raidbots.com/static/data/live/equippable-items.json",
            "http://raidbots.com/simbot/report/abc1234567/data.json",
            "http://downloads.simulationcraft.org/nightly/",
            "http://downloads.simulationcraft.org/nightly/simc-1210-win64.7z",
            "https://downloads.simulationcraft.org/nightly/",
            "https://www.simulationcraft.org/download.html",
            "https://evil.example.com/static/data/live/instances.json",
            "https://127.0.0.1/simbot/report/abc1234567/data.json",
            "https://user:pass@www.raidbots.com/static/data/live/instances.json",
            "https://www.raidbots.com:8443/static/data/live/instances.json",
            "https://www.raidbots.com/static/../secret.json",
        ] {
            assert!(
                validate_download_url(bad_url, HostPolicy::StrictRaidbotsHttps).is_err(),
                "expected strict HTTPS rejection for '{bad_url}'"
            );
            assert!(
                validate_download_url(
                    bad_url,
                    HostPolicy::RaidbotsStatic(RAIDBOTS_INSTANCES_PATH)
                )
                .is_err(),
                "expected RaidbotsStatic rejection for '{bad_url}'"
            );
            assert!(
                validate_download_url(bad_url, HostPolicy::RaidbotsReport("abc1234567")).is_err(),
                "expected RaidbotsReport rejection for '{bad_url}'"
            );
        }
    }

    #[test]
    fn raidbots_redirect_hops_enforce_exact_endpoint_allowlist() {
        let report_url =
            Url::parse("https://www.raidbots.com/simbot/report/aBcDe1234567/data.json").unwrap();
        let report_policy = HostPolicy::RaidbotsReport("aBcDe1234567");

        // Allowed: www <-> apex redirect preserving the exact report data.json path
        assert!(
            validate_redirect_hop(
                &report_url,
                "https://raidbots.com/simbot/report/aBcDe1234567/data.json",
                report_policy
            )
            .is_ok()
        );

        // Rejected: disallowed paths, query strings, fragments, different report, cross-host, HTTP
        for bad_loc in [
            "https://www.raidbots.com/other",
            "/other",
            "https://www.raidbots.com/simbot/report/aBcDe1234567/data.json?foo=bar",
            "?foo=bar",
            "https://www.raidbots.com/simbot/report/aBcDe1234567/data.json#frag",
            "#frag",
            "https://www.raidbots.com/simbot/report/other1234567/data.json",
            "https://www.raidbots.com/static/data/live/instances.json",
            "https://evil.example.com/simbot/report/aBcDe1234567/data.json",
            "http://www.raidbots.com/simbot/report/aBcDe1234567/data.json",
            "http://downloads.simulationcraft.org/nightly/",
            "https://www.raidbots.com/simbot/report/short/data.json",
            "https://www.raidbots.com/simbot/report/bad_id!12345/data.json",
        ] {
            assert!(
                validate_redirect_hop(&report_url, bad_loc, report_policy).is_err(),
                "expected redirect rejection for '{bad_loc}'"
            );
        }

        // Static endpoint policy: pinned to the exact static JSON path
        let inst_url = Url::parse(RAIDBOTS_INSTANCES_URL).unwrap();
        let inst_policy = HostPolicy::RaidbotsStatic(RAIDBOTS_INSTANCES_PATH);
        assert!(
            validate_redirect_hop(
                &inst_url,
                "https://raidbots.com/static/data/live/instances.json",
                inst_policy
            )
            .is_ok()
        );
        assert!(validate_redirect_hop(&inst_url, RAIDBOTS_EQUIPPABLE_URL, inst_policy).is_err());
        assert!(
            validate_redirect_hop(&inst_url, "/static/data/live/other.json", inst_policy).is_err()
        );
        assert!(
            validate_redirect_hop(&inst_url, "/static/data/live/instances.json?v=1", inst_policy)
                .is_err()
        );

        // General StrictRaidbotsHttps also rejects arbitrary paths, queries, and fragments
        assert!(
            validate_download_url(
                "https://www.raidbots.com/other",
                HostPolicy::StrictRaidbotsHttps
            )
            .is_err()
        );
        assert!(
            validate_download_url(
                "https://www.raidbots.com/static/data/live/instances.json?x=1",
                HostPolicy::StrictRaidbotsHttps
            )
            .is_err()
        );
        assert!(
            validate_download_url(
                "https://www.raidbots.com/static/data/live/instances.json#top",
                HostPolicy::StrictRaidbotsHttps
            )
            .is_err()
        );
    }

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
            lad.join("Programs").join("SimulationCraft").join("simc.exe"),
            PathBuf::from(r"C:\Program Files\SimulationCraft\simc.exe"),
            PathBuf::from(r"C:\Program Files (x86)\SimulationCraft\simc.exe"),
            PathBuf::from(r"C:\SimulationCraft\simc.exe"),
            home.join("SimulationCraft").join("simc.exe"),
            lad.join("NemSimCoach").join("simc").join("simc.exe"),
        ];
        assert_eq!(cands, expected);
        assert!(
            cands
                .iter()
                .all(|p| !p.to_string_lossy().to_ascii_lowercase().contains("downloads")),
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
            cands
                .iter()
                .all(|p| !p.to_string_lossy().to_ascii_lowercase().contains("downloads")),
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
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_resolve_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);

        // 1. macOS SimulationCraft.app bundle directory -> Contents/MacOS/simc
        let bundle = base.join("Applications").join("SimulationCraft.app");
        let bundle_bin = bundle.join("Contents").join("MacOS").join("simc");
        fs::create_dir_all(bundle_bin.parent().unwrap()).unwrap();
        fs::write(&bundle_bin, b"SIMC_MAC").unwrap();

        assert_eq!(resolve_simc_path_for_os(&bundle, "macos"), Some(bundle_bin.clone()));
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
        assert_eq!(
            resolve_simc_path_for_os(&win_bin, "windows"),
            Some(win_bin)
        );

        // 3. Empty or missing directory returns None
        let empty_dir = base.join("Empty");
        fs::create_dir_all(&empty_dir).unwrap();
        assert_eq!(resolve_simc_path_for_os(&empty_dir, "macos"), None);
        assert_eq!(resolve_simc_path_for_os(&base.join("Missing"), "windows"), None);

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
        assert!(!raidbots_data_ready(&base));
        let rb = base.join("shared").join("raidbots");
        write_atomic_bytes(&rb.join("rb_instances.json"), b"[]").unwrap();
        assert!(!raidbots_data_ready(&base));
        write_atomic_bytes(&rb.join("rb_equippable-items.json"), b"[]").unwrap();
        assert!(raidbots_data_ready(&base));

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
            c.args([
                "-c",
                "printf '%080d' 0; printf '%080d' 0 >&2",
            ]);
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
    fn b1_write_atomic_bytes_concurrent_and_leftover_tmp_ignored_by_discover() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_b1_atomic_concurrent_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        // Target path is an existing directory -> returns Err cleanly without leaving .tmp files.
        let dir_target = base.join("is_a_dir");
        fs::create_dir_all(&dir_target).unwrap();
        assert!(write_atomic_bytes(&dir_target, b"hello").is_err());
        let leftover_tmps: Vec<_> = fs::read_dir(&base)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftover_tmps.is_empty(), "leftover tmp files: {leftover_tmps:?}");

        // Leftover .tmp-* and .run-stage-* files must not crash or pollute engine::runs::discover.
        let out_dir = base.join("rogue").join("sub_test").join("sims").join("out");
        fs::create_dir_all(&out_dir).unwrap();
        fs::write(out_dir.join(".scan_1t.json.tmp-999-123"), b"{corrupt").unwrap();
        let stale_stage = base.join("rogue").join("sub_test").join("sims").join(".run-stage-999-1");
        fs::create_dir_all(&stale_stage).unwrap();
        fs::write(stale_stage.join("partial_1t.json"), b"{corrupt").unwrap();
        let valid_json = r#"{"version":"1210-01","sim":{"options":{"fight_style":"Patchwerk","desired_targets":1},"players":[{"name":"Nem","specialization":"Subtlety Rogue","collected_data":{"dps":{"mean":100000.0,"mean_std_dev":50.0}}}]}}"#;
        fs::write(out_dir.join("scan_1t.json"), valid_json).unwrap();
        let chars = engine::runs::discover(&base);
        assert_eq!(chars.len(), 1);
        assert_eq!(chars[0].runs.len(), 1);
        assert_eq!(chars[0].runs[0].id, "scan");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn b1_write_atomic_with_storage_full_preserves_existing_file_and_cleans_tmp() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_b1_storage_full_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let dst = base.join("settings.json");
        write_atomic_bytes(&dst, br#"{"setup_banner_dismissed":true}"#).unwrap();

        let err = write_atomic_with(&dst, |f| {
            f.write_all(b"{\"partial\":")?;
            Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "simulated disk full",
            ))
        })
        .unwrap_err();
        assert!(err.contains("simulated disk full"), "unexpected error: {err}");

        // Existing target file must remain 100% intact.
        assert_eq!(
            fs::read_to_string(&dst).unwrap(),
            r#"{"setup_banner_dismissed":true}"#
        );
        // Zero leftover .tmp-* files in directory.
        let leftover: Vec<_> = fs::read_dir(&base)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftover.is_empty(), "leftover tmp files: {leftover:?}");

        // Concurrent same-directory atomic writes must not collide on temp names.
        let mut handles = Vec::new();
        for i in 0..8 {
            let p = base.join(format!("concurrent_{i}.dat"));
            handles.push(std::thread::spawn(move || {
                for j in 0..10 {
                    write_atomic_bytes(&p, format!("val-{i}-{j}").as_bytes()).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let leftover2: Vec<_> = fs::read_dir(&base)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftover2.is_empty(), "leftover tmp files after concurrent writes: {leftover2:?}");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn f1_build_http_agent_succeeds_after_4s_response_header_delay() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 1024];
            let _ = stream.read(&mut req_buf);
            // Delay 4s before sending HTTP response headers to verify build_http_agent()
            // preserves its 30s header wait (would fail if timeout_per_read=2s were set).
            std::thread::sleep(Duration::from_secs(4));
            let body = b"{\"ok\":true}";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.write_all(body);
            let _ = stream.flush();
        });

        let agent = build_http_agent();
        let url = Url::parse(&format!("http://{addr}/slow-headers")).unwrap();
        let cancel = AtomicBool::new(false);
        let mut out = Vec::new();
        let n = fetch_to_writer_with_url(
            &agent,
            url,
            1024,
            &cancel,
            &mut out,
            |_, _| {},
            |_, _| Err("unexpected redirect".into()),
        )
        .expect("4s response-header delay must succeed under build_http_agent()");
        assert_eq!(n, 11);
        assert_eq!(out, b"{\"ok\":true}");
        let _ = server.join();
    }

    #[test]
    fn f4a_fetch_to_writer_cancels_stalled_body_well_under_3_5s() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (peer_closed_tx, peer_closed_rx) = channel::<(Instant, io::Result<usize>)>();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 1024];
            let _ = stream.read(&mut req_buf);
            // Send headers + partial body immediately, then keep the server socket open and
            // wait up to 2s to observe whether client cancel closes/resets the TCP socket.
            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 1024\r\nConnection: close\r\n\r\npartial";
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            stream
                .set_read_timeout(Some(Duration::from_millis(2500)))
                .unwrap();
            let mut probe = [0u8; 16];
            let read_res = stream.read(&mut probe);
            let _ = peer_closed_tx.send((Instant::now(), read_res));
        });

        struct ScopedReaderCounter;
        impl Drop for ScopedReaderCounter {
            fn drop(&mut self) {
                TEST_ACTIVE_STREAM_READERS.with(|cell| {
                    *cell.borrow_mut() = None;
                });
            }
        }
        let active_readers = Arc::new(AtomicUsize::new(0));
        TEST_ACTIVE_STREAM_READERS.with(|cell| {
            *cell.borrow_mut() = Some(active_readers.clone());
        });
        let _counter_scope = ScopedReaderCounter;

        let agent = build_http_agent();
        let url = Url::parse(&format!("http://{addr}/stalled-body")).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let (cancel_at_tx, cancel_at_rx) = channel::<Instant>();
        let cancel_trigger = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            let _ = cancel_at_tx.send(Instant::now());
            cancel_trigger.store(true, Ordering::Relaxed);
        });

        let t0 = Instant::now();
        let mut out = Vec::new();
        let err = fetch_to_writer_with_url(
            &agent,
            url,
            4096,
            &cancel,
            &mut out,
            |_, _| {},
            |_, _| Err("unexpected redirect".into()),
        )
        .unwrap_err();
        let elapsed = t0.elapsed();
        let leaked_threads_on_return = active_readers.load(Ordering::Acquire);
        assert!(
            matches!(err, FetchError::Cancelled),
            "expected FetchError::Cancelled, got: {err:?}"
        );
        assert!(
            elapsed < Duration::from_millis(3500),
            "cancel on stalled body took too long: {elapsed:?}"
        );

        let cancel_at = cancel_at_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let (observed_at, peer_read) = peer_closed_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("mock server probe must finish within 3s");
        let close_delay = observed_at.saturating_duration_since(cancel_at);
        let socket_closed = match &peer_read {
            Ok(0) => true,
            Ok(_) => false,
            Err(e) => !matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock),
        };
        let _ = server.join();

        assert_eq!(
            leaked_threads_on_return, 0,
            "reader thread was still alive when fetch_to_writer returned (active={leaked_threads_on_return}; peer_read={peer_read:?}, close_delay={close_delay:?})"
        );
        assert!(
            socket_closed && close_delay < Duration::from_secs(2),
            "mock server TCP socket did not observe EOF/reset within 2s after cancel: peer_read={peer_read:?}, close_delay={close_delay:?}"
        );
    }
}
