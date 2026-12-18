//! Shared in-app HTTPS + SHA-256 auto-updater for Nem Sim Coach (`v0.4.0` prep).
//!
//! Security model:
//! - Background non-blocking HTTPS check against GitHub Releases (`releases/latest`)
//! - Pure-Rust TLS (`ureq` + `rustls`/`ring` + WebPKI roots), zero OpenSSL/native-tls
//! - Automatic redirects disabled (`max_redirects(0)`); manual hop-by-hop redirect validation
//!   against a strict GitHub/CDN host allowlist (HTTPS only, no userinfo, no IP literals,
//!   no non-default ports, max 5 hops)
//! - Bounded streaming reads with `Arc<AtomicBool>` cancellation (64 KiB JSON/manifests, 100 MiB ZIPs)
//! - Mandatory fail-closed SHA-256 verification against `SHA256SUMS.txt` from the same release
//! - Zip-slip, backslash-traversal, absolute-path, drive-prefix, symlink, and size-cap defense
//! - Active local SimulationCraft run guard: never kills a running sim automatically
use crate::engine_mgr::{self, FetchError};
use crate::sim_runner::SimJobHandle;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Cursor, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use url::{Host, Url};

/// Verbatim microcopy (`3. Publisher` contract — do not alter wording).
pub mod copy {
    use super::SemVer;

    pub const BTN_CHECK_FOR_UPDATES: &str = "Check for updates";
    pub const STATUS_CHECKING: &str = "Checking for updates…";
    pub const LINK_RELEASE_NOTES: &str = "Release notes";
    pub const BTN_DOWNLOAD_UPDATE: &str = "Download & Update";
    pub const STATUS_DOWNLOADING: &str = "Downloading…";
    pub const STATUS_VERIFYING: &str = "Verifying checksum…";
    pub const BTN_CANCEL: &str = "Cancel";
    pub const BTN_RETRY: &str = "Retry";
    pub const BTN_OPEN_GITHUB_RELEASE: &str = "Open GitHub Release";
    pub const BTN_SHOW_IN_FINDER: &str = "Show in Finder";
    pub const BTN_RESTART_AND_APPLY: &str = "Restart & Apply";
    pub const BTN_LATER: &str = "Later";
    pub const MACOS_GATEKEEPER_REMINDER: &str =
        "Note: macOS may ask for Open Anyway once on the new version.";

    pub const ERR_CHECK_FAILED: &str = "Couldn't check for updates. Check your connection and try again, or open GitHub Releases.";
    pub const ERR_DOWNLOAD_FAILED: &str =
        "Download failed. Check your connection and click Retry, or open GitHub Releases.";
    pub const ERR_CHECKSUM_MISMATCH: &str = "Update aborted: SHA-256 checksum didn't match the release manifest. Nothing was changed.";
    pub const ERR_MACOS_PERMISSIONS: &str = "Couldn't replace the app in /Applications due to permissions. Click Show in Finder and drag the new app into Applications manually.";
    pub const ERR_CANCELLED: &str = "Update cancelled.";

    pub fn top_bar_pill(version: SemVer) -> String {
        format!("Update v{version}")
    }

    pub fn up_to_date(version: &str) -> String {
        format!("Up to date (v{version})")
    }

    pub fn version_available(version: SemVer) -> String {
        format!("Version v{version} is available.")
    }

    pub fn updating_and_restarting(version: SemVer) -> String {
        format!("Updating to v{version} and restarting…")
    }

    pub fn macos_finder_fallback(version: SemVer) -> String {
        format!(
            "Downloaded and verified v{version}. Drag the new app into Applications to replace the old one."
        )
    }
}

pub const GITHUB_RELEASES_LATEST_API: &str =
    "https://api.github.com/repos/Nemreaper/Nem-Sim-Coach/releases/latest";
pub const GITHUB_RELEASES_FALLBACK_URL: &str =
    "https://github.com/Nemreaper/Nem-Sim-Coach/releases/latest";
pub const UPDATER_USER_AGENT: &str = concat!("Nem-Sim-Coach/", env!("CARGO_PKG_VERSION"));
pub const GITHUB_ACCEPT_HEADER: &str = "application/vnd.github+json";

pub const ALLOWED_UPDATER_HOSTS: [&str; 4] = [
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

pub const MAX_REDIRECTS: usize = 5;
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
pub const MAX_ZIP_BYTES: u64 = 100 * 1024 * 1024;
pub const MAX_EXTRACTED_BYTES: u64 = 250 * 1024 * 1024;
pub const MAX_ZIP_ENTRIES: usize = 1024;

/// Short per-read / per-write socket timeout so cancellation wakes stalled connections promptly (~2s).
pub const UPDATER_PER_READ_TIMEOUT: Duration = Duration::from_secs(2);
pub const UPDATER_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const UPDATER_METADATA_TIMEOUT: Duration = Duration::from_secs(15);
pub const UPDATER_ZIP_TIMEOUT: Duration = Duration::from_secs(180);

/// Minimum age before a dead-PID `.staging-*` directory is swept at startup.
pub const STALE_STAGING_MAX_AGE: Duration = Duration::from_secs(10 * 60);

static STAGING_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

/// Strict 3-component SemVer (`X.Y.Z`, ASCII digits only, no prerelease/build suffix).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl SemVer {
    /// Parses a strict `X.Y.Z` version string (rejecting prefixes, suffixes, whitespace, and leading zeros).
    pub fn parse_strict(raw: &str) -> Option<Self> {
        let mut parts = raw.split('.');
        let major = parse_semver_component(parts.next()?)?;
        let minor = parse_semver_component(parts.next()?)?;
        let patch = parse_semver_component(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor,
            patch,
        })
    }

    /// Parses a strict release tag `vX.Y.Z` (lowercase `v` prefix required).
    pub fn parse_tag(tag: &str) -> Option<Self> {
        let rest = tag.strip_prefix('v')?;
        Self::parse_strict(rest)
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

fn parse_semver_component(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if s.len() > 1 && s.starts_with('0') {
        return None;
    }
    s.parse::<u64>().ok()
}

pub fn current_app_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Expected platform ZIP asset name for release tag `v<X.Y.Z>`.
pub fn expected_asset_name(version: SemVer, target_os: &str) -> Option<String> {
    match target_os {
        "windows" => Some(format!("Nem-Sim-Coach-v{version}-windows-x64.zip")),
        "macos" => Some(format!("Nem-Sim-Coach-v{version}-macos-universal.zip")),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: SemVer,
    pub tag: String,
    pub summary: String,
    pub asset_name: String,
    pub asset_url: String,
    pub checksums_url: Option<String>,
    pub release_notes_url: String,
}

#[derive(Deserialize)]
struct GhReleasePayload {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GhAssetPayload>,
}

#[derive(Deserialize)]
struct GhAssetPayload {
    name: String,
    browser_download_url: String,
}

/// Validates a URL against the strict updater security policy:
/// - HTTPS only
/// - No userinfo (`user@`)
/// - No IPv4/IPv6 literals
/// - No non-default ports
/// - Host strictly in `ALLOWED_UPDATER_HOSTS`
/// - No control characters or path traversal (`..`, `\`, `%5c`, `%00`)
pub fn validate_updater_url(raw: &str) -> Result<Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty URL".into());
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err("URL contains control characters".into());
    }
    let lower_raw = trimmed.to_ascii_lowercase();
    if lower_raw.contains("%00") {
        return Err("URL contains NUL byte".into());
    }
    let pre_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let lower_pre_query = pre_query.to_ascii_lowercase();
    if pre_query.contains("..")
        || pre_query.contains('\\')
        || lower_pre_query.contains("%2e%2e")
        || lower_pre_query.contains("%5c")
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
    if matches!(url.host(), Some(Host::Ipv4(_) | Host::Ipv6(_))) {
        return Err("IP literal hosts are not allowed".into());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "URL has no host".to_string())?
        .to_ascii_lowercase();
    if !ALLOWED_UPDATER_HOSTS.contains(&host.as_str()) {
        return Err(format!("host '{host}' is not in updater allowlist"));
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
    Ok(url)
}

/// Resolves and validates a single HTTP redirect `Location` hop against the updater policy.
pub fn validate_updater_redirect_hop(current: &Url, location: &str) -> Result<Url, String> {
    let loc = location.trim();
    if loc.is_empty() || loc.chars().any(|c| c.is_control()) {
        return Err("invalid redirect Location header".into());
    }
    let next = current
        .join(loc)
        .map_err(|e| format!("invalid redirect URL: {e}"))?;
    validate_updater_url(next.as_str())
}

/// Validates a multi-hop redirect chain (enforcing `MAX_REDIRECTS` and per-hop allowlist).
#[cfg(test)]
pub fn validate_redirect_chain(initial: &str, hops: &[&str]) -> Result<Url, String> {
    let mut current = validate_updater_url(initial)?;
    if hops.len() > MAX_REDIRECTS {
        return Err("too many redirects".into());
    }
    for loc in hops {
        current = validate_updater_redirect_hop(&current, loc)?;
    }
    Ok(current)
}

/// Extracts a concise single-line summary from GitHub release notes markdown.
fn summarize_release_body(body: Option<&str>) -> String {
    let Some(raw) = body else {
        return String::new();
    };
    for line in raw.lines() {
        let cleaned = line
            .trim()
            .trim_start_matches('#')
            .trim()
            .trim_start_matches(['-', '*', '•'])
            .trim();
        if cleaned.is_empty()
            || cleaned.eq_ignore_ascii_case("what's changed")
            || cleaned.starts_with("<!--")
        {
            continue;
        }
        let collapsed: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.chars().count() > 140 {
            let mut out: String = collapsed.chars().take(139).collect();
            out.push('…');
            return out;
        }
        return collapsed;
    }
    String::new()
}

/// Parses a GitHub `/releases/latest` payload and returns `Some(ReleaseInfo)` only when
/// a strict newer non-draft, non-prerelease version exists with a valid asset for `target_os`.
pub fn parse_github_release(
    json: &[u8],
    current_version: &str,
    target_os: &str,
) -> Result<Option<ReleaseInfo>, String> {
    let current = SemVer::parse_strict(current_version)
        .ok_or_else(|| format!("invalid current app version '{current_version}'"))?;
    let payload: GhReleasePayload =
        serde_json::from_slice(json).map_err(|e| format!("invalid release JSON: {e}"))?;
    if payload.draft || payload.prerelease {
        return Ok(None);
    }
    let Some(latest) = SemVer::parse_tag(payload.tag_name.trim()) else {
        return Ok(None);
    };
    if latest <= current {
        return Ok(None);
    }
    let Some(asset_name) = expected_asset_name(latest, target_os) else {
        return Ok(None);
    };
    let Some(asset) = payload.assets.iter().find(|a| a.name == asset_name) else {
        return Ok(None);
    };
    let asset_url = validate_updater_url(&asset.browser_download_url)?.to_string();
    let checksums_url = match payload.assets.iter().find(|a| a.name == "SHA256SUMS.txt") {
        Some(sum_asset) => Some(validate_updater_url(&sum_asset.browser_download_url)?.to_string()),
        None => None,
    };
    let tag = format!("v{latest}");
    let release_notes_url =
        format!("https://github.com/Nemreaper/Nem-Sim-Coach/releases/tag/{tag}");
    let summary = summarize_release_body(payload.body.as_deref());
    Ok(Some(ReleaseInfo {
        version: latest,
        tag,
        summary,
        asset_name,
        asset_url,
        checksums_url,
        release_notes_url,
    }))
}

/// Builds a pure-Rust TLS `ureq::Agent` configured specifically for the auto-updater:
/// - Rustls + ring + WebPKI roots
/// - Automatic redirects disabled (`max_redirects(0)`)
/// - Short per-read / per-write socket timeout (`UPDATER_PER_READ_TIMEOUT` = 2s) so
///   stalled connections wake promptly to observe `cancel` and the overall request deadline.
pub fn build_updater_http_agent() -> ureq::Agent {
    engine_mgr::ensure_rustls_provider();
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .root_certs(ureq::tls::RootCerts::WebPki)
        .build();
    let config = ureq::Agent::config_builder()
        .tls_config(tls)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_resolve(Some(UPDATER_CONNECT_TIMEOUT))
        .timeout_connect(Some(UPDATER_CONNECT_TIMEOUT))
        .timeout_per_read(Some(UPDATER_PER_READ_TIMEOUT))
        .timeout_per_write(Some(UPDATER_PER_READ_TIMEOUT))
        .timeout_recv_response(Some(UPDATER_METADATA_TIMEOUT))
        .timeout_recv_body(Some(UPDATER_ZIP_TIMEOUT))
        .build();
    ureq::Agent::new_with_config(config)
}

fn is_retryable_read_timeout(e: &io::Error) -> bool {
    if matches!(
        e.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    ) {
        return true;
    }
    e.get_ref()
        .and_then(|inner| inner.downcast_ref::<ureq::Error>())
        .is_some_and(|ue| matches!(ue, ureq::Error::Timeout(ureq::Timeout::PerRead)))
}

/// Reads from `reader` into `writer` with byte cap, overall `deadline`, and prompt cancellation
/// across `TimedOut` / `WouldBlock` / `Interrupted` / `ureq::Timeout::PerRead` socket slices.
pub fn read_stream_with_cancel_and_deadline<R, W, F>(
    reader: &mut R,
    writer: &mut W,
    max_bytes: u64,
    content_len: Option<u64>,
    cancel: &AtomicBool,
    deadline: Instant,
    mut on_progress: F,
) -> Result<u64, FetchError>
where
    R: Read,
    W: Write,
    F: FnMut(u64, Option<u64>),
{
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    on_progress(0, content_len);
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(FetchError::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(FetchError::Transport("request timed out".into()));
        }
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                total = total.saturating_add(n as u64);
                if total > max_bytes {
                    return Err(FetchError::TooLarge(max_bytes));
                }
                writer
                    .write_all(&buf[..n])
                    .map_err(|e| FetchError::Io(e.to_string()))?;
                on_progress(total, content_len);
            }
            Err(e) if is_retryable_read_timeout(&e) => {
                if cancel.load(Ordering::Relaxed) {
                    return Err(FetchError::Cancelled);
                }
                if Instant::now() >= deadline {
                    return Err(FetchError::Transport(format!("request timed out: {e}")));
                }
                continue;
            }
            Err(e) => {
                if cancel.load(Ordering::Relaxed) {
                    return Err(FetchError::Cancelled);
                }
                return Err(FetchError::Transport(e.to_string()));
            }
        }
    }
    writer.flush().map_err(|e| FetchError::Io(e.to_string()))?;
    Ok(total)
}

/// Streams an HTTPS URL into `writer` with manual hop-by-hop redirect validation, bounded
/// size cap, explicit overall deadline, and prompt `Arc<AtomicBool>` cancellation checks.
pub fn fetch_updater_to_writer<W, F>(
    agent: &ureq::Agent,
    initial_url: &str,
    accept_header: Option<&str>,
    max_bytes: u64,
    overall_timeout: Duration,
    cancel: &AtomicBool,
    writer: &mut W,
    on_progress: F,
) -> Result<u64, FetchError>
where
    W: Write,
    F: FnMut(u64, Option<u64>),
{
    let deadline = Instant::now() + overall_timeout;
    let mut current = validate_updater_url(initial_url).map_err(FetchError::Policy)?;
    for hop in 0..=MAX_REDIRECTS {
        if cancel.load(Ordering::Relaxed) {
            return Err(FetchError::Cancelled);
        }
        let Some(remaining) = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
        else {
            return Err(FetchError::Transport("request timed out".into()));
        };
        let per_op = UPDATER_PER_READ_TIMEOUT.min(remaining);
        let mut req = agent
            .get(current.as_str())
            .header("User-Agent", UPDATER_USER_AGENT)
            .config()
            .timeout_global(Some(remaining))
            .timeout_recv_body(Some(remaining))
            .timeout_per_read(Some(per_op))
            .timeout_per_write(Some(per_op))
            .build();
        if let Some(accept) = accept_header
            && current.host_str() == Some("api.github.com")
        {
            req = req.header("Accept", accept);
        }
        let resp = match req.call() {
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
            current = validate_updater_redirect_hop(&current, loc).map_err(FetchError::Policy)?;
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
        let mut reader = resp.into_body().into_reader();
        return read_stream_with_cancel_and_deadline(
            &mut reader,
            writer,
            max_bytes,
            content_len,
            cancel,
            deadline,
            on_progress,
        );
    }
    Err(FetchError::Policy("too many redirects".into()))
}

fn is_valid_manifest_filename(filename: &str) -> bool {
    !filename.is_empty()
        && filename != "."
        && filename != ".."
        && !filename.contains('/')
        && !filename.contains('\\')
        && !filename.contains(':')
        && !filename
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
}

/// Parses a `SHA256SUMS.txt` manifest in strict `sha256sum` format (`<64-hex>  <filename>`)
/// and returns the expected lowercase 64-char hex digest for `target_filename`.
/// Validates EVERY non-empty line across the entire manifest and fails closed if the manifest
/// is empty, contains ANY malformed line, contains ANY duplicate filename (for any asset),
/// or lacks `target_filename`.
pub fn parse_sha256sums(content: &str, target_filename: &str) -> Result<String, String> {
    if content.is_empty() {
        return Err("SHA256SUMS.txt is empty".into());
    }
    if !is_valid_manifest_filename(target_filename) {
        return Err("invalid target filename".into());
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut found: Option<String> = None;
    for line in content.lines() {
        if line.is_empty() {
            continue;
        }
        if line.contains('\r') {
            return Err(format!("malformed SHA256SUMS.txt line with stray CR: '{line}'"));
        }
        let Some((hash, filename)) = line.split_once("  ") else {
            return Err(format!("malformed SHA256SUMS.txt line: '{line}'"));
        };
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("malformed SHA-256 hash in manifest: '{hash}'"));
        }
        if !is_valid_manifest_filename(filename) {
            return Err(format!("invalid filename in SHA256SUMS.txt: '{filename}'"));
        }
        if !seen.insert(filename.to_string()) {
            return Err(format!("duplicate SHA256SUMS.txt entry for '{filename}'"));
        }
        if filename == target_filename {
            found = Some(hash.to_ascii_lowercase());
        }
    }
    found.ok_or_else(|| format!("SHA256SUMS.txt does not list '{target_filename}'"))
}

/// Computes the lowercase hex SHA-256 digest of an in-memory byte slice with cancellation checks.
pub fn compute_bytes_sha256(bytes: &[u8], cancel: &AtomicBool) -> Result<String, FetchError> {
    let mut hasher = Sha256::new();
    for chunk in bytes.chunks(64 * 1024) {
        if cancel.load(Ordering::Relaxed) {
            return Err(FetchError::Cancelled);
        }
        hasher.update(chunk);
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(FetchError::Cancelled);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

/// Computes the lowercase hex SHA-256 digest of a file on disk with cancellation checks.
#[cfg_attr(not(test), allow(dead_code))]
pub fn compute_file_sha256(path: &Path, cancel: &AtomicBool) -> Result<String, FetchError> {
    let mut file = File::open(path).map_err(|e| FetchError::Io(e.to_string()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(FetchError::Cancelled);
        }
        let n = file.read(&mut buf).map_err(|e| FetchError::Io(e.to_string()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

fn ct_eq_hex(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.bytes().zip(b.bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[derive(Debug, PartialEq, Eq)]
pub enum VerifyError {
    Cancelled,
    Mismatch(String),
    Io(String),
}

/// Verifies in-memory `zip_bytes` against `checksums_text` for `expected_filename` with zero
/// filesystem side effects. Fails closed on any manifest error or checksum mismatch.
pub fn verify_zip_bytes_sha256(
    zip_bytes: &[u8],
    checksums_text: &str,
    expected_filename: &str,
    cancel: &AtomicBool,
) -> Result<String, VerifyError> {
    let expected = parse_sha256sums(checksums_text, expected_filename)
        .map_err(VerifyError::Mismatch)?;
    let actual = compute_bytes_sha256(zip_bytes, cancel).map_err(|e| match e {
        FetchError::Cancelled => VerifyError::Cancelled,
        other => VerifyError::Io(other.to_string()),
    })?;
    if !ct_eq_hex(&actual, &expected) {
        return Err(VerifyError::Mismatch(format!(
            "SHA-256 mismatch for {expected_filename}: expected {expected}, got {actual}"
        )));
    }
    Ok(actual)
}

/// Verifies `zip_path` against `checksums_text` for `expected_filename`. Fails closed on any mismatch.
#[cfg_attr(not(test), allow(dead_code))]
pub fn verify_zip_sha256(
    zip_path: &Path,
    checksums_text: &str,
    expected_filename: &str,
    cancel: &AtomicBool,
) -> Result<String, VerifyError> {
    let expected = parse_sha256sums(checksums_text, expected_filename)
        .map_err(VerifyError::Mismatch)?;
    let actual = compute_file_sha256(zip_path, cancel).map_err(|e| match e {
        FetchError::Cancelled => VerifyError::Cancelled,
        other => VerifyError::Io(other.to_string()),
    })?;
    if !ct_eq_hex(&actual, &expected) {
        return Err(VerifyError::Mismatch(format!(
            "SHA-256 mismatch for {expected_filename}: expected {expected}, got {actual}"
        )));
    }
    Ok(actual)
}

/// Validates a ZIP entry path against zip-slip, backslash-traversal, absolute paths, and drive prefixes.
pub fn validate_zip_entry_path(raw: &str) -> Result<PathBuf, String> {
    if raw.is_empty() {
        return Err("empty ZIP entry path".into());
    }
    if raw.chars().any(|c| c.is_control() || c == '\0') {
        return Err("ZIP entry path contains control or NUL characters".into());
    }
    if raw.contains('\\') {
        return Err(format!("ZIP entry path contains backslash: '{raw}'"));
    }
    if raw.starts_with('/') {
        return Err(format!("ZIP entry path is absolute: '{raw}'"));
    }
    let mut clean = PathBuf::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(format!("ZIP entry path attempts directory traversal: '{raw}'"));
        }
        if seg.contains(':') {
            return Err(format!("ZIP entry path contains drive/stream prefix: '{raw}'"));
        }
        clean.push(seg);
    }
    if clean.as_os_str().is_empty() {
        return Err(format!("ZIP entry path resolves empty: '{raw}'"));
    }
    for comp in clean.components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(format!("ZIP entry path contains forbidden component: '{raw}'"));
        }
    }
    Ok(clean)
}

/// Extracts a ZIP archive from `reader` into `dest_dir` with zip-slip, symlink, entry-count,
/// and size-cap defenses.
pub fn extract_zip_reader_safely<R: Read + Seek>(
    reader: R,
    dest_dir: &Path,
    max_extracted_bytes: u64,
    cancel: &AtomicBool,
) -> Result<u64, String> {
    fs::create_dir_all(dest_dir).map_err(|e| format!("create extraction dir: {e}"))?;
    let canon_dest =
        fs::canonicalize(dest_dir).map_err(|e| format!("canonicalize extraction dir: {e}"))?;
    let mut archive = zip::ZipArchive::new(reader).map_err(|e| format!("read ZIP archive: {e}"))?;
    if archive.len() > MAX_ZIP_ENTRIES {
        return Err(format!(
            "ZIP contains too many entries ({} > {MAX_ZIP_ENTRIES})",
            archive.len()
        ));
    }

    let mut total_extracted: u64 = 0;
    let mut buf = [0u8; 64 * 1024];

    for i in 0..archive.len() {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("read ZIP entry {i}: {e}"))?;
        let raw_name = entry.name().to_string();

        // Reject Unix symlinks and special device/FIFO/socket entries.
        if entry.is_symlink() {
            return Err(format!("ZIP entry '{raw_name}' is a symlink (rejected)"));
        }
        if let Some(mode) = entry.unix_mode() {
            let ftype = mode & 0o170000;
            if ftype == 0o120000 {
                return Err(format!("ZIP entry '{raw_name}' is a Unix symlink (rejected)"));
            }
            if ftype != 0 && ftype != 0o100000 && ftype != 0o040000 {
                return Err(format!(
                    "ZIP entry '{raw_name}' has forbidden file type 0o{ftype:o}"
                ));
            }
        }

        let rel_path = validate_zip_entry_path(&raw_name)?;
        let out_path = canon_dest.join(&rel_path);

        if entry.is_dir() || raw_name.ends_with('/') {
            ensure_no_symlink_components(&canon_dest, &rel_path)?;
            fs::create_dir_all(&out_path).map_err(|e| format!("create dir '{}': {e}", raw_name))?;
            continue;
        }

        // Reject declared oversize before extracting.
        if entry.size() > max_extracted_bytes.saturating_sub(total_extracted) {
            return Err(format!(
                "ZIP extraction exceeds size limit ({max_extracted_bytes} bytes)"
            ));
        }

        if let Some(parent_rel) = rel_path.parent()
            && !parent_rel.as_os_str().is_empty()
        {
            ensure_no_symlink_components(&canon_dest, parent_rel)?;
            let parent_full = canon_dest.join(parent_rel);
            fs::create_dir_all(&parent_full)
                .map_err(|e| format!("create parent dir for '{raw_name}': {e}"))?;
            let canon_parent = fs::canonicalize(&parent_full)
                .map_err(|e| format!("canonicalize parent dir: {e}"))?;
            if !canon_parent.starts_with(&canon_dest) {
                return Err(format!("ZIP entry '{raw_name}' escapes extraction root"));
            }
        }
        if let Ok(meta) = fs::symlink_metadata(&out_path)
            && meta.file_type().is_symlink()
        {
            return Err(format!("target path for '{raw_name}' is a symlink"));
        }

        let mut out_file =
            File::create(&out_path).map_err(|e| format!("create extracted file '{raw_name}': {e}"))?;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            let n = entry
                .read(&mut buf)
                .map_err(|e| format!("extract '{raw_name}': {e}"))?;
            if n == 0 {
                break;
            }
            total_extracted = total_extracted.saturating_add(n as u64);
            if total_extracted > max_extracted_bytes {
                return Err(format!(
                    "ZIP extraction exceeds size limit ({max_extracted_bytes} bytes)"
                ));
            }
            out_file
                .write_all(&buf[..n])
                .map_err(|e| format!("write extracted file '{raw_name}': {e}"))?;
        }
        out_file
            .flush()
            .map_err(|e| format!("flush extracted file '{raw_name}': {e}"))?;

        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            let perm = if (mode & 0o111) != 0 { 0o755 } else { 0o644 };
            fs::set_permissions(&out_path, fs::Permissions::from_mode(perm))
                .map_err(|e| format!("chmod extracted file '{raw_name}': {e}"))?;
        }
    }

    Ok(total_extracted)
}

/// Extracts an in-memory ZIP byte slice into `dest_dir` safely.
pub fn extract_zip_bytes_safely(
    zip_bytes: &[u8],
    dest_dir: &Path,
    max_extracted_bytes: u64,
    cancel: &AtomicBool,
) -> Result<u64, String> {
    extract_zip_reader_safely(Cursor::new(zip_bytes), dest_dir, max_extracted_bytes, cancel)
}

/// Extracts a ZIP archive on disk into `dest_dir` with zip-slip, symlink, entry-count, and size-cap defenses.
#[cfg_attr(not(test), allow(dead_code))]
pub fn extract_zip_safely(
    zip_path: &Path,
    dest_dir: &Path,
    max_extracted_bytes: u64,
    cancel: &AtomicBool,
) -> Result<u64, String> {
    let file = File::open(zip_path).map_err(|e| format!("open ZIP: {e}"))?;
    extract_zip_reader_safely(file, dest_dir, max_extracted_bytes, cancel)
}

fn ensure_no_symlink_components(base: &Path, rel: &Path) -> Result<(), String> {
    let mut cur = base.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        if let Ok(meta) = fs::symlink_metadata(&cur)
            && meta.file_type().is_symlink()
        {
            return Err(format!("symlink encountered in extraction path: {}", cur.display()));
        }
    }
    Ok(())
}

/// Returns `<path>.old` (e.g. `NemSimCoach.exe` -> `NemSimCoach.exe.old`).
pub fn append_old_suffix(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".old");
    PathBuf::from(os)
}

/// Removes leftover `<exe>.old` and sibling `simcoach.exe.old` silently if present
/// (only when the corresponding live executable exists so a lone rollback backup is never deleted).
pub fn cleanup_stale_old_binaries_at(exe_path: &Path) {
    let old_exe = append_old_suffix(exe_path);
    if exe_path.exists() {
        let _ = fs::remove_file(old_exe);
    }
    if let Some(parent) = exe_path.parent()
        && parent.join("simcoach.exe").exists()
    {
        let _ = fs::remove_file(parent.join("simcoach.exe.old"));
    }
}

/// Parses `.staging-<pid>-<ms>` (and optional `-<seq>` collision suffix) into `(pid, timestamp_ms)`.
/// Also normalizes legacy nanosecond timestamps (`> 1_000_000_000_000_000`) down to milliseconds.
pub fn parse_staging_dir_name(name: &str) -> Option<(u32, u128)> {
    let rest = name.strip_prefix(".staging-")?;
    let mut parts = rest.split('-');
    let pid = parts.next()?.parse::<u32>().ok()?;
    let raw_ts = parts.next()?.parse::<u128>().ok()?;
    if let Some(seq) = parts.next() {
        if seq.is_empty() || !seq.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if parts.next().is_some() {
            return None;
        }
    }
    let ts_ms = if raw_ts > 1_000_000_000_000_000 {
        raw_ts / 1_000_000
    } else {
        raw_ts
    };
    Some((pid, ts_ms))
}

/// Removes the `.staging-*` parent root when `staged_dir` is `<.staging-*>/extracted`,
/// otherwise removes `staged_dir` itself.
pub fn cleanup_staging_dir_root(staged_dir: &Path) {
    if let Some(parent) = staged_dir.parent()
        && parent
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.starts_with(".staging-"))
    {
        let _ = fs::remove_dir_all(parent);
    } else {
        let _ = fs::remove_dir_all(staged_dir);
    }
}

#[cfg(windows)]
fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return true;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_INVALID_PARAMETER: i32 = 87;
    unsafe extern "system" {
        fn OpenProcess(
            dw_desired_access: u32,
            b_inherit_handle: i32,
            dw_process_id: u32,
        ) -> *mut std::ffi::c_void;
        fn GetExitCodeProcess(h_process: *mut std::ffi::c_void, lp_exit_code: *mut u32) -> i32;
        fn CloseHandle(h_object: *mut std::ffi::c_void) -> i32;
    }
    // SAFETY: Standard Win32 kernel32 process query with valid out-pointer; handle closed before return.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return match io::Error::last_os_error().raw_os_error() {
                Some(ERROR_INVALID_PARAMETER) => false,
                Some(ERROR_ACCESS_DENIED) => true,
                _ => true,
            };
        }
        let mut exit_code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut exit_code);
        CloseHandle(handle);
        if ok == 0 {
            return true;
        }
        exit_code == STILL_ACTIVE
    }
}

#[cfg(unix)]
fn is_process_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return true;
    }
    const EPERM: i32 = 1;
    const ESRCH: i32 = 3;
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    // SAFETY: Signal 0 only checks process existence; pid is strictly positive (1..=i32::MAX).
    let rc = unsafe { kill(pid as i32, 0) };
    if rc == 0 {
        return true;
    }
    match io::Error::last_os_error().raw_os_error() {
        Some(ESRCH) => false,
        Some(EPERM) => true,
        _ => true,
    }
}

#[cfg(not(any(windows, unix)))]
fn is_process_alive(_pid: u32) -> bool {
    true
}

/// Sweeps ONLY stale `.staging-*` directories in `updates_dir`:
/// - Never touches non-`.staging-*` entries (e.g. macOS Finder fallback `v0.4.0/`) or symlinks.
/// - Never deletes a staging dir belonging to `current_pid` or ANY currently alive PID.
/// - Deletes dead-PID (or unparseable legacy) staging dirs only once older than `max_age`.
pub fn cleanup_stale_staging_dirs_in<F>(
    updates_dir: &Path,
    current_pid: u32,
    now: SystemTime,
    max_age: Duration,
    is_pid_alive: F,
) where
    F: Fn(u32) -> bool,
{
    let Ok(entries) = fs::read_dir(updates_dir) else {
        return;
    };
    let now_ms = now
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let max_age_ms = max_age.as_millis();

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.starts_with(".staging-") {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_dir() {
            continue;
        }

        if let Some((pid, ts_ms)) = parse_staging_dir_name(&name) {
            if pid == current_pid || is_pid_alive(pid) {
                continue;
            }
            if now_ms.saturating_sub(ts_ms) >= max_age_ms {
                let _ = fs::remove_dir_all(&path);
            }
        } else {
            let mtime_age = meta
                .modified()
                .ok()
                .and_then(|m| now.duration_since(m).ok());
            if mtime_age.is_some_and(|age| age >= max_age) {
                let _ = fs::remove_dir_all(&path);
            }
        }
    }
}

/// Startup cleanup: removes leftover `<current_exe>.old`, sibling `simcoach.exe.old`, and ONLY
/// stale dead-PID `.staging-*` directories in `<app_data>/updates/`.
pub fn cleanup_stale_old_binary() {
    if let Ok(exe) = std::env::current_exe() {
        cleanup_stale_old_binaries_at(&exe);
    }
    if let Some(app_data) = crate::model::app_data_dir() {
        let updates_dir = app_data.join("updates");
        cleanup_stale_staging_dirs_in(
            &updates_dir,
            std::process::id(),
            SystemTime::now(),
            STALE_STAGING_MAX_AGE,
            is_process_alive,
        );
    }
}

fn is_regular_non_symlink_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.file_type().is_file())
        .unwrap_or(false)
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn is_regular_non_symlink_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
        .unwrap_or(false)
}

fn ensure_backup_safe_to_replace(live: &Path, backup: &Path) -> Result<(), String> {
    let live_exists = fs::symlink_metadata(live).is_ok();
    let backup_exists = fs::symlink_metadata(backup).is_ok();
    if backup_exists {
        if !live_exists {
            return Err(format!(
                "refusing to overwrite backup {}: live {} is missing (preserving backup from prior incomplete rollback)",
                backup.display(),
                live.display()
            ));
        }
        return Err(format!(
            "refusing to overwrite existing backup {} while retrying update; restore or remove it before retrying",
            backup.display()
        ));
    }
    Ok(())
}

fn copy_and_sync_file(src: &Path, dst: &Path) -> Result<(), String> {
    let mut reader = File::open(src).map_err(|e| format!("open {}: {e}", src.display()))?;
    let mut writer = File::create(dst).map_err(|e| format!("create {}: {e}", dst.display()))?;
    io::copy(&mut reader, &mut writer)
        .map_err(|e| format!("copy {} -> {}: {e}", src.display(), dst.display()))?;
    writer
        .sync_all()
        .map_err(|e| format!("sync {}: {e}", dst.display()))?;
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowsSwapResult {
    pub exe_path: PathBuf,
    pub old_exe_path: PathBuf,
    pub cli_swapped: bool,
    pub cli_path: Option<PathBuf>,
    pub old_cli_path: Option<PathBuf>,
}

fn restore_windows_binary_with<F>(
    live_path: &Path,
    old_path: &Path,
    label: &str,
    pid: u32,
    replace_fn: &mut F,
) -> Result<(), String>
where
    F: FnMut(&Path, &Path) -> Result<(), String>,
{
    let mut errs = Vec::new();
    let rb_tmp = live_path
        .parent()
        .map(|parent| parent.join(format!(".{label}.rb-{pid}")));
    let mut moved_live = false;
    if fs::symlink_metadata(live_path).is_ok()
        && let Some(ref rb) = rb_tmp
    {
        match replace_fn(live_path, rb) {
            Ok(()) => moved_live = true,
            Err(e) => errs.push(format!("move replaced {label} aside: {e}")),
        }
    }
    match replace_fn(old_path, live_path) {
        Ok(()) => {
            if moved_live
                && let Some(ref rb) = rb_tmp
            {
                let _ = fs::remove_file(rb);
            }
            if errs.is_empty() {
                Ok(())
            } else {
                Err(errs.join("; "))
            }
        }
        Err(e) => {
            errs.push(format!(
                "restore {label} ({} -> {}): {e}",
                old_path.display(),
                live_path.display()
            ));
            Err(errs.join("; "))
        }
    }
}

fn apply_windows_swap_with_replacer<F>(
    current_exe: &Path,
    staged_dir: &Path,
    mut replace_fn: F,
) -> Result<WindowsSwapResult, String>
where
    F: FnMut(&Path, &Path) -> Result<(), String>,
{
    let staged_exe = staged_dir.join("NemSimCoach.exe");
    if !is_regular_non_symlink_file(&staged_exe) {
        return Err("extracted update is missing NemSimCoach.exe".into());
    }
    let install_dir = current_exe
        .parent()
        .ok_or_else(|| "cannot determine install directory".to_string())?;
    let old_exe = append_old_suffix(current_exe);
    ensure_backup_safe_to_replace(current_exe, &old_exe)?;

    let sibling_cli = install_dir.join("simcoach.exe");
    let old_cli = append_old_suffix(&sibling_cli);
    ensure_backup_safe_to_replace(&sibling_cli, &old_cli)?;

    let pid = std::process::id();

    // Stage the new binary on the same volume as current_exe BEFORE touching running binaries.
    // If install_dir is read-only, this fails cleanly with zero modifications.
    let new_exe_tmp = install_dir.join(format!(".NemSimCoach.exe.new-{pid}"));
    if let Err(e) = copy_and_sync_file(&staged_exe, &new_exe_tmp) {
        let _ = fs::remove_file(&new_exe_tmp);
        return Err(e);
    }

    let staged_cli = staged_dir.join("simcoach.exe");
    let swap_cli =
        is_regular_non_symlink_file(&sibling_cli) && is_regular_non_symlink_file(&staged_cli);
    let new_cli_tmp = install_dir.join(format!(".simcoach.exe.new-{pid}"));
    if swap_cli && let Err(e) = copy_and_sync_file(&staged_cli, &new_cli_tmp) {
        let _ = fs::remove_file(&new_exe_tmp);
        let _ = fs::remove_file(&new_cli_tmp);
        return Err(e);
    }

    if let Err(e) = ensure_backup_safe_to_replace(current_exe, &old_exe) {
        let _ = fs::remove_file(&new_exe_tmp);
        let _ = fs::remove_file(&new_cli_tmp);
        return Err(e);
    }
    if let Err(e) = replace_fn(current_exe, &old_exe) {
        let _ = fs::remove_file(&new_exe_tmp);
        let _ = fs::remove_file(&new_cli_tmp);
        return Err(format!("rename running NemSimCoach.exe to .old: {e}"));
    }

    if let Err(e) = replace_fn(&new_exe_tmp, current_exe) {
        let rb = restore_windows_binary_with(
            current_exe,
            &old_exe,
            "NemSimCoach.exe",
            pid,
            &mut replace_fn,
        );
        let _ = fs::remove_file(&new_exe_tmp);
        let _ = fs::remove_file(&new_cli_tmp);
        return match rb {
            Ok(()) => Err(format!("install new NemSimCoach.exe: {e} (rolled back cleanly)")),
            Err(rb_err) => Err(format!(
                "install new NemSimCoach.exe: {e}; rollback failed: {rb_err}"
            )),
        };
    }

    if swap_cli {
        if let Err(e) = ensure_backup_safe_to_replace(&sibling_cli, &old_cli) {
            let rb = restore_windows_binary_with(
                current_exe,
                &old_exe,
                "NemSimCoach.exe",
                pid,
                &mut replace_fn,
            );
            let _ = fs::remove_file(&new_cli_tmp);
            return match rb {
                Ok(()) => Err(format!("{e} (rolled back cleanly)")),
                Err(rb_err) => Err(format!("{e}; rollback failed: {rb_err}")),
            };
        }
        if let Err(e) = replace_fn(&sibling_cli, &old_cli) {
            // Roll back NemSimCoach.exe so both binaries stay consistent.
            let rb = restore_windows_binary_with(
                current_exe,
                &old_exe,
                "NemSimCoach.exe",
                pid,
                &mut replace_fn,
            );
            let _ = fs::remove_file(&new_cli_tmp);
            return match rb {
                Ok(()) => Err(format!(
                    "rename sibling simcoach.exe to .old: {e} (rolled back cleanly)"
                )),
                Err(rb_err) => Err(format!(
                    "rename sibling simcoach.exe to .old: {e}; rollback failed: {rb_err}"
                )),
            };
        }
        if let Err(e) = replace_fn(&new_cli_tmp, &sibling_cli) {
            let mut rb_errs = Vec::new();
            if let Err(cli_rb) = restore_windows_binary_with(
                &sibling_cli,
                &old_cli,
                "simcoach.exe",
                pid,
                &mut replace_fn,
            ) {
                rb_errs.push(cli_rb);
            }
            if let Err(exe_rb) = restore_windows_binary_with(
                current_exe,
                &old_exe,
                "NemSimCoach.exe",
                pid,
                &mut replace_fn,
            ) {
                rb_errs.push(exe_rb);
            }
            let _ = fs::remove_file(&new_cli_tmp);
            return if rb_errs.is_empty() {
                Err(format!("install new simcoach.exe: {e} (rolled back cleanly)"))
            } else {
                Err(format!(
                    "install new simcoach.exe: {e}; rollback failed: {}",
                    rb_errs.join("; ")
                ))
            };
        }
        return Ok(WindowsSwapResult {
            exe_path: current_exe.to_path_buf(),
            old_exe_path: old_exe,
            cli_swapped: true,
            cli_path: Some(sibling_cli),
            old_cli_path: Some(old_cli),
        });
    }

    Ok(WindowsSwapResult {
        exe_path: current_exe.to_path_buf(),
        old_exe_path: old_exe,
        cli_swapped: false,
        cli_path: None,
        old_cli_path: None,
    })
}

/// Performs the atomic Windows binary swap (and optional sibling `simcoach.exe` swap) using
/// `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)` via `engine_mgr::atomic_replace_file`.
/// Rolls back ALL swapped binaries with checked results on any swap failure before returning an error.
pub fn apply_windows_swap(
    current_exe: &Path,
    staged_dir: &Path,
) -> Result<WindowsSwapResult, String> {
    apply_windows_swap_with_replacer(current_exe, staged_dir, engine_mgr::atomic_replace_file)
}

fn rollback_windows_swap_with_replacer<F>(
    swap: &WindowsSwapResult,
    mut replace_fn: F,
) -> Result<(), String>
where
    F: FnMut(&Path, &Path) -> Result<(), String>,
{
    let pid = std::process::id();
    let mut errs = Vec::new();
    if let (Some(cli), Some(old_cli)) = (&swap.cli_path, &swap.old_cli_path)
        && let Err(e) = restore_windows_binary_with(
            cli,
            old_cli,
            "simcoach.exe",
            pid,
            &mut replace_fn,
        )
    {
        errs.push(e);
    }
    if let Err(e) = restore_windows_binary_with(
        &swap.exe_path,
        &swap.old_exe_path,
        "NemSimCoach.exe",
        pid,
        &mut replace_fn,
    ) {
        errs.push(e);
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("; "))
    }
}

/// Rolls back a completed Windows swap (both `simcoach.exe` and `NemSimCoach.exe`) if
/// relaunching the new binary fails, returning any rollback failure details.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn rollback_windows_swap(swap: &WindowsSwapResult) -> Result<(), String> {
    rollback_windows_swap_with_replacer(swap, engine_mgr::atomic_replace_file)
}

/// Swaps Windows binaries and launches the updated executable via `spawn_new_exe`, rolling back
/// BOTH binaries with checked error propagation if spawning fails.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn apply_windows_update_with_spawner<F>(
    current_exe: &Path,
    staged_dir: &Path,
    spawn_new_exe: F,
) -> Result<ApplyOutcome, String>
where
    F: FnOnce(&Path) -> io::Result<()>,
{
    let swap = apply_windows_swap(current_exe, staged_dir)?;
    if let Err(spawn_err) = spawn_new_exe(&swap.exe_path) {
        return match rollback_windows_swap(&swap) {
            Ok(()) => Err(format!(
                "relaunch updated NemSimCoach.exe: {spawn_err} (rolled back cleanly)"
            )),
            Err(rb_err) => Err(format!(
                "relaunch updated NemSimCoach.exe: {spawn_err}; rollback failed: {rb_err}"
            )),
        };
    }
    cleanup_staging_dir_root(staged_dir);
    Ok(ApplyOutcome::Restarting)
}

/// Detects if `exe_path` is inside a macOS `.app` bundle (`<App>.app/Contents/MacOS/<bin>`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn detect_macos_app_bundle(exe_path: &Path) -> Option<PathBuf> {
    let macos_dir = exe_path.parent()?;
    if macos_dir.file_name()?.to_str()? != "MacOS" {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name()?.to_str()? != "Contents" {
        return None;
    }
    let app_dir = contents_dir.parent()?;
    let name = app_dir.file_name()?.to_str()?;
    if name.ends_with(".app") {
        Some(app_dir.to_path_buf())
    } else {
        None
    }
}

/// Returns true if `path` is under macOS Gatekeeper App Translocation (`/AppTranslocation/`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn is_macos_translocated(path: &Path) -> bool {
    path.to_string_lossy().contains("/AppTranslocation/")
}

/// Validates extracted `Nem Sim Coach.app` bundle in `staged_dir` (checking `symlink_metadata()`
/// on bundle root, `Contents`, `Contents/MacOS`, `Contents/Info.plist`, and `Contents/MacOS/NemSimCoach`
/// to reject any symlink at any level before `chmod`), and propagates `0o755` permission errors.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn validate_macos_staged_bundle(staged_dir: &Path) -> Result<PathBuf, String> {
    let app_dir = staged_dir.join("Nem Sim Coach.app");
    if !is_regular_non_symlink_dir(&app_dir) {
        return Err("extracted macOS bundle is missing or symlinked Nem Sim Coach.app".into());
    }
    let contents_dir = app_dir.join("Contents");
    if !is_regular_non_symlink_dir(&contents_dir) {
        return Err("extracted macOS bundle is missing or symlinked Contents directory".into());
    }
    let macos_dir = contents_dir.join("MacOS");
    if !is_regular_non_symlink_dir(&macos_dir) {
        return Err(
            "extracted macOS bundle is missing or symlinked Contents/MacOS directory".into(),
        );
    }
    let info_plist = contents_dir.join("Info.plist");
    if !is_regular_non_symlink_file(&info_plist) {
        return Err("extracted macOS bundle is missing or symlinked Contents/Info.plist".into());
    }
    let main_bin = macos_dir.join("NemSimCoach");
    if !is_regular_non_symlink_file(&main_bin) {
        return Err(
            "extracted macOS bundle is missing or symlinked Contents/MacOS/NemSimCoach".into(),
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&main_bin, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod Contents/MacOS/NemSimCoach: {e}"))?;
        let cli_bin = macos_dir.join("simcoach");
        if is_regular_non_symlink_file(&cli_bin) {
            fs::set_permissions(&cli_bin, fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("chmod Contents/MacOS/simcoach: {e}"))?;
        }
    }
    Ok(app_dir)
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn copy_dir_recursive_no_symlinks(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("refusing to copy symlink: {}", path.display()),
            ));
        }
        let target = dst.join(entry.file_name());
        if meta.is_dir() {
            copy_dir_recursive_no_symlinks(&path, &target)?;
        } else if meta.is_file() {
            fs::copy(&path, &target)?;
            #[cfg(unix)]
            {
                fs::set_permissions(&target, meta.permissions())?;
            }
        }
    }
    Ok(())
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
enum MacSwapError {
    PermissionDenied(String),
    Other(String),
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn rollback_macos_bundle(
    bundle: &Path,
    old_bundle: &Path,
    rollback_tmp: &Path,
) -> Result<(), String> {
    let mut errs = Vec::new();
    let moved_failed = if fs::symlink_metadata(bundle).is_ok() {
        match fs::rename(bundle, rollback_tmp) {
            Ok(()) => true,
            Err(e) => {
                errs.push(format!("move failed bundle aside: {e}"));
                false
            }
        }
    } else {
        false
    };
    if let Err(e) = fs::rename(old_bundle, bundle) {
        errs.push(format!(
            "restore backup bundle {} -> {}: {e}",
            old_bundle.display(),
            bundle.display()
        ));
    } else if moved_failed {
        let _ = fs::remove_dir_all(rollback_tmp);
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("; "))
    }
}

/// Replaces `bundle` with `staged_app` while keeping the backup `.app` intact until `launch_open`
/// confirms exit code `0`. Rolls back with checked error propagation on any swap or launch error,
/// and removes the backup `.app` and staging directory ONLY after `launch_open` succeeds.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn apply_macos_bundle_swap_and_launch<F>(
    bundle: &Path,
    staged_app: &Path,
    staged_dir: &Path,
    launch_open: F,
) -> Result<(), MacSwapError>
where
    F: FnOnce(&Path) -> Result<(), String>,
{
    let parent = bundle
        .parent()
        .ok_or_else(|| MacSwapError::Other("bundle has no parent directory".into()))?;
    let pid = std::process::id();
    let new_bundle = parent.join(format!(".Nem Sim Coach.app.new-{pid}"));
    let old_bundle = parent.join(format!(".Nem Sim Coach.app.old-{pid}"));
    let rollback_tmp = parent.join(format!(".Nem Sim Coach.app.rb-{pid}"));
    let live_exists = fs::symlink_metadata(bundle).is_ok();
    let backup_exists = fs::symlink_metadata(&old_bundle).is_ok();
    if backup_exists {
        if !live_exists {
            return Err(MacSwapError::Other(format!(
                "refusing to overwrite backup bundle {}: live {} is missing (preserving backup from prior incomplete rollback)",
                old_bundle.display(),
                bundle.display()
            )));
        }
        return Err(MacSwapError::Other(format!(
            "refusing to remove existing backup bundle {} while retrying update; restore or remove it before retrying",
            old_bundle.display()
        )));
    }
    let _ = fs::remove_dir_all(&new_bundle);
    let _ = fs::remove_dir_all(&rollback_tmp);

    if let Err(e) = copy_dir_recursive_no_symlinks(staged_app, &new_bundle) {
        let _ = fs::remove_dir_all(&new_bundle);
        return if e.kind() == io::ErrorKind::PermissionDenied {
            Err(MacSwapError::PermissionDenied(format!(
                "copy staged Nem Sim Coach.app: {e}"
            )))
        } else {
            Err(MacSwapError::Other(format!(
                "copy staged Nem Sim Coach.app: {e}"
            )))
        };
    }

    if let Err(e) = fs::rename(bundle, &old_bundle) {
        let _ = fs::remove_dir_all(&new_bundle);
        return if e.kind() == io::ErrorKind::PermissionDenied {
            Err(MacSwapError::PermissionDenied(format!(
                "backup Nem Sim Coach.app: {e}"
            )))
        } else {
            Err(MacSwapError::Other(format!("backup Nem Sim Coach.app: {e}")))
        };
    }

    if let Err(e) = fs::rename(&new_bundle, bundle) {
        let rb = rollback_macos_bundle(bundle, &old_bundle, &rollback_tmp);
        let _ = fs::remove_dir_all(&new_bundle);
        return match rb {
            Ok(()) if e.kind() == io::ErrorKind::PermissionDenied => Err(
                MacSwapError::PermissionDenied(format!("replace Nem Sim Coach.app: {e}")),
            ),
            Ok(()) => Err(MacSwapError::Other(format!(
                "replace Nem Sim Coach.app: {e} (rolled back cleanly)"
            ))),
            Err(rb_err) => Err(MacSwapError::Other(format!(
                "replace Nem Sim Coach.app: {e}; rollback failed: {rb_err}"
            ))),
        };
    }

    // Keep `old_bundle` intact until `open -n <bundle>` exits 0!
    if let Err(launch_err) = launch_open(bundle) {
        return match rollback_macos_bundle(bundle, &old_bundle, &rollback_tmp) {
            Ok(()) => Err(MacSwapError::Other(format!(
                "relaunch Nem Sim Coach.app: {launch_err} (rolled back cleanly)"
            ))),
            Err(rb_err) => Err(MacSwapError::Other(format!(
                "relaunch Nem Sim Coach.app: {launch_err}; rollback failed: {rb_err}"
            ))),
        };
    }

    // Only remove backup `.app` and staging dir AFTER `open -n` exits 0.
    let _ = fs::remove_dir_all(&old_bundle);
    cleanup_staging_dir_root(staged_dir);
    Ok(())
}

#[cfg(target_os = "macos")]
fn dir_is_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".nemsimcoach-write-probe-{}", std::process::id()));
    match File::create(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Reveals a path in macOS Finder (`open -R <path>`).
pub fn reveal_in_finder(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        Err("Finder reveal is only available on macOS".into())
    }
}

/// Opens a strictly validated GitHub Release URL for Nem-Sim-Coach in the default browser.
pub fn open_github_release_url(raw_url: Option<&str>) -> Result<(), String> {
    let safe_url = raw_url
        .filter(|u| is_safe_release_notes_url(u))
        .unwrap_or(GITHUB_RELEASES_FALLBACK_URL);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        Command::new("cmd")
            .args(["/C", "start", "", safe_url])
            .creation_flags(engine_mgr::CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(safe_url)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("xdg-open")
            .arg(safe_url)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn is_safe_release_notes_url(raw: &str) -> bool {
    let Ok(url) = validate_updater_url(raw) else {
        return false;
    };
    if url.host_str() != Some("github.com") || url.query().is_some() || url.fragment().is_some() {
        return false;
    }
    let path = url.path();
    path.starts_with("/Nemreaper/Nem-Sim-Coach/releases/")
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'/' | b'.' | b'-' | b'_'))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApplyOutcome {
    Restarting,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    MacFinderFallback {
        staged_app_path: PathBuf,
        permission_denied: bool,
    },
}

/// Applies an already-verified staged update directory for the current OS.
pub fn apply_verified_update(
    app_data: &Path,
    release: &ReleaseInfo,
    staged_dir: &Path,
) -> Result<ApplyOutcome, String> {
    #[cfg(windows)]
    {
        let _ = (app_data, release);
        let current_exe =
            std::env::current_exe().map_err(|e| format!("locate current executable: {e}"))?;
        apply_windows_update_with_spawner(&current_exe, staged_dir, |exe| {
            Command::new(exe).spawn().map(|_| ())
        })
    }

    #[cfg(target_os = "macos")]
    {
        let staged_app = validate_macos_staged_bundle(staged_dir)?;
        let current_exe = std::env::current_exe().ok();
        let current_bundle = current_exe.as_deref().and_then(detect_macos_app_bundle);

        if let Some(bundle) = &current_bundle
            && !is_macos_translocated(bundle)
            && let Some(parent) = bundle.parent()
        {
            if dir_is_writable(parent) {
                match apply_macos_bundle_swap_and_launch(bundle, &staged_app, staged_dir, |b| {
                    match Command::new("open").args(["-n"]).arg(b).status() {
                        Ok(status) if status.success() => Ok(()),
                        Ok(status) => Err(format!("open -n exited with status {status}")),
                        Err(e) => Err(format!("spawn open -n: {e}")),
                    }
                }) {
                    Ok(()) => return Ok(ApplyOutcome::Restarting),
                    Err(MacSwapError::PermissionDenied(_)) => {
                        let fallback_app = stage_macos_finder_fallback(
                            app_data,
                            release,
                            &staged_app,
                            staged_dir,
                        )?;
                        let _ = reveal_in_finder(&fallback_app);
                        return Ok(ApplyOutcome::MacFinderFallback {
                            staged_app_path: fallback_app,
                            permission_denied: true,
                        });
                    }
                    Err(MacSwapError::Other(e)) => return Err(e),
                }
            } else {
                let in_applications = parent == Path::new("/Applications");
                let fallback_app =
                    stage_macos_finder_fallback(app_data, release, &staged_app, staged_dir)?;
                let _ = reveal_in_finder(&fallback_app);
                return Ok(ApplyOutcome::MacFinderFallback {
                    staged_app_path: fallback_app,
                    permission_denied: in_applications,
                });
            }
        }

        let fallback_app = stage_macos_finder_fallback(app_data, release, &staged_app, staged_dir)?;
        let _ = reveal_in_finder(&fallback_app);
        Ok(ApplyOutcome::MacFinderFallback {
            staged_app_path: fallback_app,
            permission_denied: false,
        })
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = (app_data, release, staged_dir);
        Err("In-app apply is supported on Windows and macOS; use Open GitHub Release.".into())
    }
}

#[cfg(target_os = "macos")]
fn stage_macos_finder_fallback(
    app_data: &Path,
    release: &ReleaseInfo,
    staged_app: &Path,
    temp_staging_dir: &Path,
) -> Result<PathBuf, String> {
    let version_dir = app_data.join("updates").join(&release.tag);
    fs::create_dir_all(&version_dir).map_err(|e| format!("create updates version dir: {e}"))?;
    let dest_app = version_dir.join("Nem Sim Coach.app");
    if dest_app.exists() {
        let _ = fs::remove_dir_all(&dest_app);
    }
    if fs::rename(staged_app, &dest_app).is_err() {
        copy_dir_recursive_no_symlinks(staged_app, &dest_app)
            .map_err(|e| format!("stage Nem Sim Coach.app for Finder: {e}"))?;
    }
    cleanup_staging_dir_root(temp_staging_dir);
    Ok(dest_app)
}

/// Messages sent from background update threads to the egui UI loop.
#[derive(Clone, Debug)]
pub enum UpdaterMsg {
    CheckUpToDate {
        manual: bool,
    },
    CheckFound {
        release: ReleaseInfo,
        manual: bool,
    },
    CheckFailed {
        manual: bool,
        details: String,
    },
    DownloadProgress {
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
    },
    Verifying,
    VerifiedReady {
        release: ReleaseInfo,
        staged_dir: PathBuf,
    },
    DownloadFailed {
        release: ReleaseInfo,
        message: String,
        details: String,
    },
    ApplySucceeded {
        release: ReleaseInfo,
        outcome: ApplyOutcome,
    },
    ApplyFailed {
        release: ReleaseInfo,
        staged_dir: PathBuf,
        message: String,
        details: String,
    },
    Cancelled,
}

/// Action returned by `UpdaterController::poll` for the UI shell to execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdaterPollAction {
    None,
    StartApplyNow,
    CloseForRestart { version: SemVer },
}

pub struct UpdaterJobHandle {
    pub rx: Receiver<UpdaterMsg>,
    cancel: Arc<AtomicBool>,
}

impl UpdaterJobHandle {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Drop for UpdaterJobHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Spawns a non-blocking HTTPS check against GitHub `releases/latest`.
pub fn start_update_check(manual: bool, ctx: eframe::egui::Context) -> UpdaterJobHandle {
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    std::thread::spawn(move || {
        let agent = build_updater_http_agent();
        let mut bytes = Vec::new();
        match fetch_updater_to_writer(
            &agent,
            GITHUB_RELEASES_LATEST_API,
            Some(GITHUB_ACCEPT_HEADER),
            MAX_MANIFEST_BYTES,
            UPDATER_METADATA_TIMEOUT,
            &c,
            &mut bytes,
            |_, _| {},
        ) {
            Ok(_) => match parse_github_release(&bytes, current_app_version(), std::env::consts::OS)
            {
                Ok(Some(release)) => {
                    let _ = tx.send(UpdaterMsg::CheckFound { release, manual });
                }
                Ok(None) => {
                    let _ = tx.send(UpdaterMsg::CheckUpToDate { manual });
                }
                Err(e) => {
                    let _ = tx.send(UpdaterMsg::CheckFailed { manual, details: e });
                }
            },
            Err(FetchError::Cancelled) => {
                let _ = tx.send(UpdaterMsg::Cancelled);
            }
            Err(e) => {
                let _ = tx.send(UpdaterMsg::CheckFailed {
                    manual,
                    details: e.to_string(),
                });
            }
        }
        ctx.request_repaint();
    });
    UpdaterJobHandle { rx, cancel }
}

/// RAII staging guard that deletes its `.staging-<pid>-<ms>` directory on Drop unless disarmed.
struct TempStagingGuard {
    updates_root: PathBuf,
    created_updates_root: bool,
    path: PathBuf,
    armed: bool,
}

impl TempStagingGuard {
    fn create(app_data: &Path) -> Result<Self, String> {
        let updates_root = app_data.join("updates");
        let created_updates_root = !updates_root.exists();
        fs::create_dir_all(&updates_root).map_err(|e| format!("create updates dir: {e}"))?;
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let pid = std::process::id();
        let mut path = updates_root.join(format!(".staging-{pid}-{millis}"));
        if path.exists() {
            let seq = STAGING_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            path = updates_root.join(format!(".staging-{pid}-{millis}-{seq}"));
        }
        fs::create_dir_all(&path).map_err(|e| format!("create staging dir: {e}"))?;
        Ok(Self {
            updates_root,
            created_updates_root,
            path,
            armed: true,
        })
    }

    fn disarm(mut self) -> PathBuf {
        self.armed = false;
        self.path.clone()
    }
}

impl Drop for TempStagingGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_dir_all(&self.path);
            if self.created_updates_root {
                let _ = fs::remove_dir(&self.updates_root);
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum StageError {
    Cancelled,
    Checksum(String),
    Io(String),
}

/// Verifies in-memory `zip_bytes` against `checksums_text` FIRST (with zero filesystem side effects),
/// and ONLY after SHA-256 passes creates the PID-scoped staging directory, extracts the archive
/// safely, and validates the expected platform payload.
pub fn verify_and_stage_zip_bytes(
    app_data: &Path,
    checksums_text: &str,
    expected_filename: &str,
    zip_bytes: &[u8],
    validate_platform_payload: bool,
    cancel: &AtomicBool,
) -> Result<PathBuf, StageError> {
    // 1. Mandatory fail-closed in-memory SHA-256 verification BEFORE touching the filesystem.
    match verify_zip_bytes_sha256(zip_bytes, checksums_text, expected_filename, cancel) {
        Ok(_) => {}
        Err(VerifyError::Cancelled) => return Err(StageError::Cancelled),
        Err(VerifyError::Mismatch(details)) => return Err(StageError::Checksum(details)),
        Err(VerifyError::Io(details)) => return Err(StageError::Io(details)),
    }

    // 2. Only after SHA-256 passes: create PID-scoped staging dir and extract Cursor<Vec<u8>>.
    let staging = TempStagingGuard::create(app_data).map_err(StageError::Io)?;
    let extract_dir = staging.path.join("extracted");
    if let Err(e) = extract_zip_bytes_safely(zip_bytes, &extract_dir, MAX_EXTRACTED_BYTES, cancel) {
        if cancel.load(Ordering::Relaxed) || e == "cancelled" {
            return Err(StageError::Cancelled);
        }
        return Err(StageError::Checksum(format!("ZIP extraction rejected: {e}")));
    }

    // 3. Verify expected platform payload exists inside extracted dir before disarming RAII guard.
    if validate_platform_payload {
        #[cfg(windows)]
        if !is_regular_non_symlink_file(&extract_dir.join("NemSimCoach.exe")) {
            return Err(StageError::Checksum(
                "Extracted release archive is missing NemSimCoach.exe".into(),
            ));
        }
        #[cfg(target_os = "macos")]
        validate_macos_staged_bundle(&extract_dir).map_err(|e| {
            if e.starts_with("chmod ") {
                StageError::Io(e)
            } else {
                StageError::Checksum(e)
            }
        })?;
    }

    let _staged_root = staging.disarm();
    Ok(extract_dir)
}

/// Spawns the background download, mandatory fail-closed in-memory SHA-256 verification,
/// and safe ZIP extraction (zero filesystem writes prior to SHA-256 verification).
pub fn start_update_download(
    release: ReleaseInfo,
    app_data: PathBuf,
    ctx: eframe::egui::Context,
) -> UpdaterJobHandle {
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    std::thread::spawn(move || {
        // Fail closed immediately if the release omitted SHA256SUMS.txt (zero fs writes).
        let Some(checksums_url) = release.checksums_url.clone() else {
            let _ = tx.send(UpdaterMsg::DownloadFailed {
                release,
                message: copy::ERR_CHECKSUM_MISMATCH.into(),
                details: "Release is missing SHA256SUMS.txt".into(),
            });
            ctx.request_repaint();
            return;
        };

        let agent = build_updater_http_agent();

        // 1. Download & strictly validate SHA256SUMS.txt in memory (<= 64 KiB, 15s deadline).
        let mut sums_bytes = Vec::new();
        match fetch_updater_to_writer(
            &agent,
            &checksums_url,
            None,
            MAX_MANIFEST_BYTES,
            UPDATER_METADATA_TIMEOUT,
            &c,
            &mut sums_bytes,
            |_, _| {},
        ) {
            Ok(_) => {}
            Err(FetchError::Cancelled) => {
                let _ = tx.send(UpdaterMsg::Cancelled);
                ctx.request_repaint();
                return;
            }
            Err(e) => {
                let _ = tx.send(UpdaterMsg::DownloadFailed {
                    release,
                    message: copy::ERR_DOWNLOAD_FAILED.into(),
                    details: format!("Fetch SHA256SUMS.txt failed: {e}"),
                });
                ctx.request_repaint();
                return;
            }
        }
        let sums_text = match String::from_utf8(sums_bytes) {
            Ok(s) => s,
            Err(e) => {
                let _ = tx.send(UpdaterMsg::DownloadFailed {
                    release,
                    message: copy::ERR_CHECKSUM_MISMATCH.into(),
                    details: format!("SHA256SUMS.txt is not valid UTF-8: {e}"),
                });
                ctx.request_repaint();
                return;
            }
        };
        if let Err(e) = parse_sha256sums(&sums_text, &release.asset_name) {
            let _ = tx.send(UpdaterMsg::DownloadFailed {
                release,
                message: copy::ERR_CHECKSUM_MISMATCH.into(),
                details: e,
            });
            ctx.request_repaint();
            return;
        }

        // 2. Stream release ZIP into a bounded in-memory Vec<u8> (<= 100 MiB, 180s deadline).
        let mut zip_bytes: Vec<u8> = Vec::new();
        let mut last_reported: u64 = 0;
        let dl_res = fetch_updater_to_writer(
            &agent,
            &release.asset_url,
            None,
            MAX_ZIP_BYTES,
            UPDATER_ZIP_TIMEOUT,
            &c,
            &mut zip_bytes,
            |done, total| {
                if done == 0
                    || total.is_some_and(|t| done >= t)
                    || done.saturating_sub(last_reported) >= 128 * 1024
                {
                    last_reported = done;
                    let _ = tx.send(UpdaterMsg::DownloadProgress {
                        downloaded_bytes: done,
                        total_bytes: total,
                    });
                    ctx.request_repaint();
                }
            },
        );
        match dl_res {
            Ok(_) => {}
            Err(FetchError::Cancelled) => {
                let _ = tx.send(UpdaterMsg::Cancelled);
                ctx.request_repaint();
                return;
            }
            Err(e) => {
                let _ = tx.send(UpdaterMsg::DownloadFailed {
                    release,
                    message: copy::ERR_DOWNLOAD_FAILED.into(),
                    details: format!("ZIP download failed: {e}"),
                });
                ctx.request_repaint();
                return;
            }
        }

        // 3. In-memory SHA-256 verification BEFORE any directory/file creation, then stage & extract.
        let _ = tx.send(UpdaterMsg::Verifying);
        ctx.request_repaint();
        match verify_and_stage_zip_bytes(
            &app_data,
            &sums_text,
            &release.asset_name,
            &zip_bytes,
            true,
            &c,
        ) {
            Ok(extract_dir) => {
                let _ = tx.send(UpdaterMsg::VerifiedReady {
                    release,
                    staged_dir: extract_dir,
                });
            }
            Err(StageError::Cancelled) => {
                let _ = tx.send(UpdaterMsg::Cancelled);
            }
            Err(StageError::Checksum(details)) => {
                let _ = tx.send(UpdaterMsg::DownloadFailed {
                    release,
                    message: copy::ERR_CHECKSUM_MISMATCH.into(),
                    details,
                });
            }
            Err(StageError::Io(details)) => {
                let _ = tx.send(UpdaterMsg::DownloadFailed {
                    release,
                    message: copy::ERR_DOWNLOAD_FAILED.into(),
                    details,
                });
            }
        }
        ctx.request_repaint();
    });
    UpdaterJobHandle { rx, cancel }
}

fn start_update_apply_with<F, N>(
    release: ReleaseInfo,
    staged_dir: PathBuf,
    sim_job: Option<SimJobHandle>,
    notify: N,
    apply_fn: F,
) -> UpdaterJobHandle
where
    F: FnOnce(&ReleaseInfo, &Path) -> Result<ApplyOutcome, String> + Send + 'static,
    N: FnOnce() + Send + 'static,
{
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    std::thread::spawn(move || {
        // Cancel and reap any running local sim on the worker thread so egui never stalls.
        if let Some(job) = sim_job {
            job.cancel();
            drop(job);
        }
        match apply_fn(&release, &staged_dir) {
            Ok(outcome) => {
                let _ = tx.send(UpdaterMsg::ApplySucceeded { release, outcome });
            }
            Err(details) => {
                let message = if details.to_ascii_lowercase().contains("permission denied")
                    && cfg!(target_os = "macos")
                {
                    copy::ERR_MACOS_PERMISSIONS.to_string()
                } else {
                    copy::ERR_DOWNLOAD_FAILED.to_string()
                };
                let _ = tx.send(UpdaterMsg::ApplyFailed {
                    release,
                    staged_dir,
                    message,
                    details,
                });
            }
        }
        notify();
    });
    UpdaterJobHandle { rx, cancel }
}

/// Spawns a background apply worker (cancelling any active local sim off the UI thread,
/// swapping binaries/bundles, and relaunching) posting `UpdaterMsg` back to egui.
pub fn start_update_apply(
    release: ReleaseInfo,
    staged_dir: PathBuf,
    app_data: PathBuf,
    sim_job: Option<SimJobHandle>,
    ctx: eframe::egui::Context,
) -> UpdaterJobHandle {
    start_update_apply_with(
        release,
        staged_dir,
        sim_job,
        move || ctx.request_repaint(),
        move |rel, dir| apply_verified_update(&app_data, rel, dir),
    )
}

/// UI-facing updater phase.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdatePhase {
    Idle,
    Checking {
        manual: bool,
    },
    UpToDate {
        version: String,
    },
    Available(ReleaseInfo),
    Downloading {
        release: ReleaseInfo,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
    },
    Verifying {
        release: ReleaseInfo,
    },
    ReadyToApply {
        release: ReleaseInfo,
        staged_dir: PathBuf,
        paused_for_sim: bool,
    },
    Applying {
        release: ReleaseInfo,
    },
    MacFinderFallback {
        release: ReleaseInfo,
        staged_app_path: PathBuf,
        permission_denied: bool,
    },
    Error {
        message: String,
        details: Option<String>,
        retry_release: Option<ReleaseInfo>,
        retry_staged_dir: Option<PathBuf>,
        finder_fallback_path: Option<PathBuf>,
    },
}

/// Owns the updater state machine, background job handle, drawer visibility, and session snooze.
pub struct UpdaterController {
    pub phase: UpdatePhase,
    pub drawer_open: bool,
    pub snoozed_version: Option<SemVer>,
    pub last_known_release: Option<ReleaseInfo>,
    job: Option<UpdaterJobHandle>,
}

impl Default for UpdaterController {
    fn default() -> Self {
        Self {
            phase: UpdatePhase::Idle,
            drawer_open: false,
            snoozed_version: None,
            last_known_release: None,
            job: None,
        }
    }
}

impl Drop for UpdaterController {
    fn drop(&mut self) {
        if let Some(job) = self.job.take() {
            job.cancel();
        }
        self.cleanup_temp_staging();
    }
}

impl UpdaterController {
    pub fn is_busy(&self) -> bool {
        matches!(
            self.phase,
            UpdatePhase::Checking { .. }
                | UpdatePhase::Downloading { .. }
                | UpdatePhase::Verifying { .. }
                | UpdatePhase::Applying { .. }
        )
    }

    pub fn is_applying(&self) -> bool {
        matches!(self.phase, UpdatePhase::Applying { .. })
    }

    pub fn can_start_apply(&self) -> bool {
        if self.is_busy() {
            return false;
        }
        match &self.phase {
            UpdatePhase::ReadyToApply { .. } => true,
            UpdatePhase::Error {
                retry_release: Some(_),
                retry_staged_dir: Some(dir),
                ..
            } => dir.is_dir(),
            _ => false,
        }
    }

    pub fn start_check(&mut self, manual: bool, ctx: &eframe::egui::Context) {
        if self.is_busy() {
            return;
        }
        if manual {
            self.snoozed_version = None;
        }
        self.cleanup_temp_staging();
        self.phase = UpdatePhase::Checking { manual };
        self.job = Some(start_update_check(manual, ctx.clone()));
    }

    pub fn start_download(
        &mut self,
        release: ReleaseInfo,
        app_data: PathBuf,
        ctx: &eframe::egui::Context,
    ) {
        if self.is_busy() {
            return;
        }
        self.cleanup_temp_staging();
        self.snoozed_version = None;
        self.last_known_release = Some(release.clone());
        self.drawer_open = true;
        self.phase = UpdatePhase::Downloading {
            release: release.clone(),
            downloaded_bytes: 0,
            total_bytes: None,
        };
        self.job = Some(start_update_download(release, app_data, ctx.clone()));
    }

    fn take_apply_target(&mut self) -> Option<(ReleaseInfo, PathBuf)> {
        if self.is_busy() {
            return None;
        }
        match &self.phase {
            UpdatePhase::ReadyToApply {
                release,
                staged_dir,
                ..
            } => Some((release.clone(), staged_dir.clone())),
            UpdatePhase::Error {
                retry_release: Some(release),
                retry_staged_dir: Some(staged_dir),
                ..
            } if staged_dir.is_dir() => Some((release.clone(), staged_dir.clone())),
            _ => None,
        }
    }

    /// Starts applying a verified staged update on a background worker thread.
    pub fn start_apply(
        &mut self,
        app_data: PathBuf,
        sim_job: Option<SimJobHandle>,
        ctx: &eframe::egui::Context,
    ) {
        let Some((release, staged_dir)) = self.take_apply_target() else {
            return;
        };
        self.last_known_release = Some(release.clone());
        self.drawer_open = true;
        self.phase = UpdatePhase::Applying {
            release: release.clone(),
        };
        self.job = Some(start_update_apply(
            release,
            staged_dir,
            app_data,
            sim_job,
            ctx.clone(),
        ));
    }

    #[cfg(test)]
    fn start_apply_with<F, N>(&mut self, sim_job: Option<SimJobHandle>, notify: N, apply_fn: F)
    where
        F: FnOnce(&ReleaseInfo, &Path) -> Result<ApplyOutcome, String> + Send + 'static,
        N: FnOnce() + Send + 'static,
    {
        let Some((release, staged_dir)) = self.take_apply_target() else {
            return;
        };
        self.last_known_release = Some(release.clone());
        self.drawer_open = true;
        self.phase = UpdatePhase::Applying {
            release: release.clone(),
        };
        self.job = Some(start_update_apply_with(
            release,
            staged_dir,
            sim_job,
            notify,
            apply_fn,
        ));
    }

    pub fn cancel_active(&mut self) {
        if let Some(job) = self.job.take() {
            job.cancel();
        }
        self.cleanup_temp_staging();
        self.phase = UpdatePhase::Error {
            message: copy::ERR_CANCELLED.into(),
            details: None,
            retry_release: self.last_known_release.clone(),
            retry_staged_dir: None,
            finder_fallback_path: None,
        };
        self.drawer_open = true;
    }

    pub fn snooze_current(&mut self) {
        if let Some(ver) = self.active_version() {
            self.snoozed_version = Some(ver);
        }
        self.drawer_open = false;
    }

    pub fn dismiss_error(&mut self) {
        self.cleanup_temp_staging();
        self.drawer_open = false;
        if let Some(rel) = self.last_known_release.clone() {
            self.phase = UpdatePhase::Available(rel);
        } else {
            self.phase = UpdatePhase::Idle;
        }
    }

    pub fn active_version(&self) -> Option<SemVer> {
        match &self.phase {
            UpdatePhase::Available(r)
            | UpdatePhase::Downloading { release: r, .. }
            | UpdatePhase::Verifying { release: r }
            | UpdatePhase::ReadyToApply { release: r, .. }
            | UpdatePhase::Applying { release: r }
            | UpdatePhase::MacFinderFallback { release: r, .. } => Some(r.version),
            _ => None,
        }
    }

    /// Returns the top-bar pill text iff the top-bar update pill should be displayed.
    pub fn top_bar_pill_text(&self) -> Option<String> {
        match &self.phase {
            UpdatePhase::Available(r) => {
                if self.snoozed_version == Some(r.version) {
                    None
                } else {
                    Some(copy::top_bar_pill(r.version))
                }
            }
            UpdatePhase::Downloading {
                downloaded_bytes,
                total_bytes,
                ..
            } => {
                if let Some(tot) = total_bytes
                    && *tot > 0
                {
                    let pct = ((*downloaded_bytes as f64 / *tot as f64) * 100.0)
                        .clamp(0.0, 100.0)
                        .round() as u32;
                    Some(format!("{} {pct}%", copy::STATUS_DOWNLOADING))
                } else {
                    Some(copy::STATUS_DOWNLOADING.to_string())
                }
            }
            UpdatePhase::Verifying { .. } => Some(copy::STATUS_VERIFYING.to_string()),
            UpdatePhase::ReadyToApply { release, .. }
            | UpdatePhase::Applying { release }
            | UpdatePhase::MacFinderFallback { release, .. } => {
                Some(copy::top_bar_pill(release.version))
            }
            _ => None,
        }
    }

    /// Handles completion of verified download+extraction.
    ///
    /// Active local sim guard: if `sim_running` is true, pauses in `ReadyToApply`
    /// (`paused_for_sim = true`) and returns `false` so the running sim is NEVER killed.
    /// If `sim_running` is false, stores `ReadyToApply` (`paused_for_sim = false`) and
    /// returns `true` so the caller can immediately start background apply & restart.
    pub fn handle_verified_ready(
        &mut self,
        release: ReleaseInfo,
        staged_dir: PathBuf,
        sim_running: bool,
    ) -> bool {
        self.last_known_release = Some(release.clone());
        self.drawer_open = true;
        self.phase = UpdatePhase::ReadyToApply {
            release,
            staged_dir,
            paused_for_sim: sim_running,
        };
        !sim_running
    }

    /// Polls background messages and returns any UI action (`StartApplyNow` or `CloseForRestart`).
    pub fn poll(&mut self, sim_running: bool) -> UpdaterPollAction {
        let mut finished = false;
        let mut action = UpdaterPollAction::None;
        let mut msgs = Vec::new();
        if let Some(job) = &self.job {
            while let Ok(msg) = job.rx.try_recv() {
                msgs.push(msg);
            }
        }
        for msg in msgs {
            match msg {
                UpdaterMsg::CheckUpToDate { manual } => {
                    finished = true;
                    if manual {
                        self.phase = UpdatePhase::UpToDate {
                            version: current_app_version().to_string(),
                        };
                    } else {
                        self.phase = UpdatePhase::Idle;
                    }
                }
                UpdaterMsg::CheckFound { release, manual } => {
                    finished = true;
                    self.last_known_release = Some(release.clone());
                    let snoozed = self.snoozed_version == Some(release.version);
                    self.phase = UpdatePhase::Available(release);
                    if manual {
                        self.snoozed_version = None;
                        self.drawer_open = true;
                    } else if snoozed {
                        self.drawer_open = false;
                    }
                }
                UpdaterMsg::CheckFailed { manual, details } => {
                    finished = true;
                    if manual {
                        self.phase = UpdatePhase::Error {
                            message: copy::ERR_CHECK_FAILED.into(),
                            details: Some(details),
                            retry_release: None,
                            retry_staged_dir: None,
                            finder_fallback_path: None,
                        };
                        self.drawer_open = true;
                    } else {
                        // Silent background startup failure: zero noise when offline.
                        self.phase = UpdatePhase::Idle;
                    }
                }
                UpdaterMsg::DownloadProgress {
                    downloaded_bytes,
                    total_bytes,
                } => {
                    if let UpdatePhase::Downloading {
                        downloaded_bytes: d,
                        total_bytes: t,
                        ..
                    } = &mut self.phase
                    {
                        *d = downloaded_bytes;
                        *t = total_bytes;
                    }
                }
                UpdaterMsg::Verifying => {
                    if let UpdatePhase::Downloading { release, .. } = &self.phase {
                        self.phase = UpdatePhase::Verifying {
                            release: release.clone(),
                        };
                    }
                }
                UpdaterMsg::VerifiedReady {
                    release,
                    staged_dir,
                } => {
                    finished = true;
                    if self.handle_verified_ready(release, staged_dir, sim_running) {
                        action = UpdaterPollAction::StartApplyNow;
                    }
                }
                UpdaterMsg::DownloadFailed {
                    release,
                    message,
                    details,
                } => {
                    finished = true;
                    self.last_known_release = Some(release.clone());
                    self.phase = UpdatePhase::Error {
                        message,
                        details: Some(details),
                        retry_release: Some(release),
                        retry_staged_dir: None,
                        finder_fallback_path: None,
                    };
                    self.drawer_open = true;
                }
                UpdaterMsg::ApplySucceeded { release, outcome } => {
                    finished = true;
                    match outcome {
                        ApplyOutcome::Restarting => {
                            action = UpdaterPollAction::CloseForRestart {
                                version: release.version,
                            };
                        }
                        ApplyOutcome::MacFinderFallback {
                            staged_app_path,
                            permission_denied,
                        } => {
                            self.phase = UpdatePhase::MacFinderFallback {
                                release,
                                staged_app_path,
                                permission_denied,
                            };
                            self.drawer_open = true;
                        }
                    }
                }
                UpdaterMsg::ApplyFailed {
                    release,
                    staged_dir,
                    message,
                    details,
                } => {
                    finished = true;
                    self.last_known_release = Some(release.clone());
                    self.phase = UpdatePhase::Error {
                        message,
                        details: Some(details),
                        retry_release: Some(release),
                        retry_staged_dir: Some(staged_dir),
                        finder_fallback_path: None,
                    };
                    self.drawer_open = true;
                }
                UpdaterMsg::Cancelled => {
                    finished = true;
                    self.phase = UpdatePhase::Error {
                        message: copy::ERR_CANCELLED.into(),
                        details: None,
                        retry_release: self.last_known_release.clone(),
                        retry_staged_dir: None,
                        finder_fallback_path: None,
                    };
                    self.drawer_open = true;
                }
            }
        }
        if finished {
            self.job = None;
        }
        action
    }

    /// Removes temporary staging directory owned by `ReadyToApply` or retained by an apply `Error`
    /// (never removes a macOS Finder fallback bundle).
    pub fn cleanup_temp_staging(&mut self) {
        match &self.phase {
            UpdatePhase::ReadyToApply { staged_dir, .. } => {
                cleanup_staging_dir_root(staged_dir);
            }
            UpdatePhase::Error {
                retry_staged_dir: Some(staged_dir),
                ..
            } => {
                cleanup_staging_dir_root(staged_dir);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;

    fn unique_test_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("{prefix}_{}_{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sha256_hex_bytes(data: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(data);
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn semver_strict_parsing_and_comparison() {
        let v030 = SemVer::parse_strict("0.3.0").unwrap();
        let v040 = SemVer::parse_strict("0.4.0").unwrap();
        let v031 = SemVer::parse_strict("0.3.1").unwrap();
        let v100 = SemVer::parse_strict("1.0.0").unwrap();
        let v0100 = SemVer::parse_strict("0.10.0").unwrap();

        assert!(v040 > v030);
        assert!(v031 > v030);
        assert!(v100 > v040);
        assert!(v0100 > v040);
        assert_eq!(v030, SemVer::parse_tag("v0.3.0").unwrap());
        assert_eq!(v040.to_string(), "0.4.0");

        // Reject malformed, prerelease, build metadata, uppercase V, leading zeros, extra components
        for bad in [
            "",
            "0.3",
            "0.3.0.1",
            "0.4.0-rc.1",
            "0.4.0+build1",
            "v0.4.0",
            "V0.4.0",
            "01.2.3",
            "0.02.3",
            "0.2.03",
            "0.4.x",
            " 0.4.0",
            "0.4.0 ",
        ] {
            assert_eq!(
                SemVer::parse_strict(bad),
                None,
                "expected strict rejection for '{bad}'"
            );
        }

        for bad_tag in ["0.4.0", "V0.4.0", "v0.4.0-beta.1", "v0.4", "v0.4.0+meta", "release-0.4.0"]
        {
            assert_eq!(
                SemVer::parse_tag(bad_tag),
                None,
                "expected tag rejection for '{bad_tag}'"
            );
        }
    }

    #[test]
    fn github_release_parser_filters_draft_prerelease_older_and_malformed() {
        let valid_json = br###"{
            "tag_name": "v0.4.0",
            "draft": false,
            "prerelease": false,
            "body": "## What's Changed\n- Added in-app HTTPS + SHA-256 auto-updater\n- Polished Sim tab",
            "assets": [
                {
                    "name": "Nem-Sim-Coach-v0.4.0-windows-x64.zip",
                    "browser_download_url": "https://github.com/Nemreaper/Nem-Sim-Coach/releases/download/v0.4.0/Nem-Sim-Coach-v0.4.0-windows-x64.zip"
                },
                {
                    "name": "Nem-Sim-Coach-v0.4.0-macos-universal.zip",
                    "browser_download_url": "https://github.com/Nemreaper/Nem-Sim-Coach/releases/download/v0.4.0/Nem-Sim-Coach-v0.4.0-macos-universal.zip"
                },
                {
                    "name": "SHA256SUMS.txt",
                    "browser_download_url": "https://github.com/Nemreaper/Nem-Sim-Coach/releases/download/v0.4.0/SHA256SUMS.txt"
                }
            ]
        }"###;

        // Newer release accepted for Windows & macOS
        let win_rel = parse_github_release(valid_json, "0.3.0", "windows")
            .unwrap()
            .unwrap();
        assert_eq!(win_rel.version, SemVer::parse_strict("0.4.0").unwrap());
        assert_eq!(win_rel.asset_name, "Nem-Sim-Coach-v0.4.0-windows-x64.zip");
        assert!(win_rel.checksums_url.is_some());
        assert_eq!(
            win_rel.summary,
            "Added in-app HTTPS + SHA-256 auto-updater"
        );
        assert_eq!(
            win_rel.release_notes_url,
            "https://github.com/Nemreaper/Nem-Sim-Coach/releases/tag/v0.4.0"
        );

        let mac_rel = parse_github_release(valid_json, "0.3.0", "macos")
            .unwrap()
            .unwrap();
        assert_eq!(
            mac_rel.asset_name,
            "Nem-Sim-Coach-v0.4.0-macos-universal.zip"
        );

        // Equal and older versions return None
        assert_eq!(
            parse_github_release(valid_json, "0.4.0", "windows").unwrap(),
            None
        );
        assert_eq!(
            parse_github_release(valid_json, "0.5.0", "windows").unwrap(),
            None
        );

        // Draft and prerelease are ignored
        let draft = br#"{"tag_name":"v0.4.0","draft":true,"prerelease":false,"assets":[]}"#;
        assert_eq!(
            parse_github_release(draft, "0.3.0", "windows").unwrap(),
            None
        );
        let pre = br#"{"tag_name":"v0.4.0","draft":false,"prerelease":true,"assets":[]}"#;
        assert_eq!(
            parse_github_release(pre, "0.3.0", "windows").unwrap(),
            None
        );

        // Malformed tag ignored
        let bad_tag = br#"{"tag_name":"v0.4.0-rc.1","draft":false,"prerelease":false,"assets":[]}"#;
        assert_eq!(
            parse_github_release(bad_tag, "0.3.0", "windows").unwrap(),
            None
        );
    }

    #[test]
    fn redirect_hop_allowlist_and_ssrf_rejection() {
        // Valid GitHub & GitHub CDN URLs and redirect chain
        let valid_urls = [
            "https://api.github.com/repos/Nemreaper/Nem-Sim-Coach/releases/latest",
            "https://github.com/Nemreaper/Nem-Sim-Coach/releases/download/v0.4.0/SHA256SUMS.txt",
            "https://objects.githubusercontent.com/github-production-release-asset-2e65be/123?X-Amz-Algorithm=AWS4-HMAC-SHA256",
            "https://release-assets.githubusercontent.com/github-production-release-asset/abc?sig=xyz",
        ];
        for u in valid_urls {
            assert!(validate_updater_url(u).is_ok(), "expected valid URL: {u}");
        }

        let chain_ok = validate_redirect_chain(
            "https://github.com/Nemreaper/Nem-Sim-Coach/releases/download/v0.4.0/Nem-Sim-Coach-v0.4.0-windows-x64.zip",
            &[
                "https://release-assets.githubusercontent.com/asset/1?token=a",
                "https://objects.githubusercontent.com/bucket/file.zip?sig=b",
            ],
        );
        assert!(chain_ok.is_ok());

        // Reject HTTP, non-allowlisted hosts, subdomain spoofs, userinfo, IP literals, non-default ports, traversal
        let bad_urls = [
            "http://github.com/Nemreaper/Nem-Sim-Coach/releases/latest",
            "http://objects.githubusercontent.com/asset.zip",
            "https://evil.com/Nem-Sim-Coach.zip",
            "https://github.com.evil.com/releases/download/v0.4.0/a.zip",
            "https://sub.objects.githubusercontent.com/a.zip",
            "https://user:pass@github.com/Nemreaper/Nem-Sim-Coach",
            "https://user@api.github.com/repos/Nemreaper/Nem-Sim-Coach/releases/latest",
            "https://127.0.0.1/releases/latest",
            "https://169.254.169.254/latest/meta-data/",
            "https://[::1]/releases/latest",
            "https://github.com:8443/Nemreaper/Nem-Sim-Coach",
            "https://api.github.com:80/repos/Nemreaper/Nem-Sim-Coach/releases/latest",
            "https://github.com/Nemreaper/../etc/passwd",
            "https://github.com/Nemreaper/%2e%2e/etc/passwd",
            "https://github.com/Nemreaper/a%5cb",
            "https://github.com/Nemreaper/a%00b",
            "file:///C:/Windows/System32/cmd.exe",
            "ftp://github.com/a.zip",
        ];
        for b in bad_urls {
            assert!(
                validate_updater_url(b).is_err(),
                "expected rejection for '{b}'"
            );
        }

        // Redirect hop downgrading to HTTP or escaping allowlist must be rejected
        let base =
            Url::parse("https://github.com/Nemreaper/Nem-Sim-Coach/releases/download/v0.4.0/a.zip")
                .unwrap();
        assert!(validate_updater_redirect_hop(&base, "http://objects.githubusercontent.com/a").is_err());
        assert!(validate_updater_redirect_hop(&base, "https://attacker.example/a.zip").is_err());
        assert!(validate_updater_redirect_hop(&base, "https://127.0.0.1/a.zip").is_err());

        // > MAX_REDIRECTS (5) rejected
        let too_many = [
            "https://github.com/1",
            "https://github.com/2",
            "https://github.com/3",
            "https://github.com/4",
            "https://github.com/5",
            "https://github.com/6",
        ];
        assert!(validate_redirect_chain("https://github.com/0", &too_many).is_err());
    }

    #[test]
    fn sha256sums_parsing_and_fail_closed_verification() {
        let dir = unique_test_dir("nem_sim_coach_sha256_test");
        let zip_path = dir.join("Nem-Sim-Coach-v0.4.0-windows-x64.zip");
        let payload = b"verified-release-archive-bytes";
        fs::write(&zip_path, payload).unwrap();
        let good_hash = sha256_hex_bytes(payload);
        let other_hash = sha256_hex_bytes(b"macos-bytes");

        let manifest = format!(
            "{other_hash}  Nem-Sim-Coach-v0.4.0-macos-universal.zip\n{good_hash}  Nem-Sim-Coach-v0.4.0-windows-x64.zip\n"
        );
        let cancel = AtomicBool::new(false);

        // Matching hash succeeds
        assert_eq!(
            verify_zip_sha256(
                &zip_path,
                &manifest,
                "Nem-Sim-Coach-v0.4.0-windows-x64.zip",
                &cancel
            )
            .unwrap(),
            good_hash
        );

        // Missing asset fails closed
        assert!(matches!(
            verify_zip_sha256(
                &zip_path,
                &manifest,
                "Nem-Sim-Coach-v0.4.0-linux-x64.zip",
                &cancel
            ),
            Err(VerifyError::Mismatch(_))
        ));

        // Wrong hash fails closed
        let tampered_manifest = format!("{other_hash}  Nem-Sim-Coach-v0.4.0-windows-x64.zip\n");
        assert!(matches!(
            verify_zip_sha256(
                &zip_path,
                &tampered_manifest,
                "Nem-Sim-Coach-v0.4.0-windows-x64.zip",
                &cancel
            ),
            Err(VerifyError::Mismatch(_))
        ));

        // Malformed manifest lines (single space, short hash, non-hex, duplicate, empty) fail closed
        assert!(parse_sha256sums("", "Nem-Sim-Coach-v0.4.0-windows-x64.zip").is_err());
        assert!(
            parse_sha256sums(
                &format!("{good_hash} Nem-Sim-Coach-v0.4.0-windows-x64.zip"),
                "Nem-Sim-Coach-v0.4.0-windows-x64.zip"
            )
            .is_err()
        );
        assert!(
            parse_sha256sums(
                "deadbeef  Nem-Sim-Coach-v0.4.0-windows-x64.zip",
                "Nem-Sim-Coach-v0.4.0-windows-x64.zip"
            )
            .is_err()
        );
        let bad_hex = "g".repeat(64);
        assert!(
            parse_sha256sums(
                &format!("{bad_hex}  Nem-Sim-Coach-v0.4.0-windows-x64.zip"),
                "Nem-Sim-Coach-v0.4.0-windows-x64.zip"
            )
            .is_err()
        );
        let dup = format!(
            "{good_hash}  Nem-Sim-Coach-v0.4.0-windows-x64.zip\n{good_hash}  Nem-Sim-Coach-v0.4.0-windows-x64.zip\n"
        );
        assert!(parse_sha256sums(&dup, "Nem-Sim-Coach-v0.4.0-windows-x64.zip").is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn zip_extraction_rejects_zip_slip_backslash_absolute_drive_symlink_and_oversize() {
        let dir = unique_test_dir("nem_sim_coach_zip_sec_test");
        let cancel = AtomicBool::new(false);

        let make_zip = |name: &str, entry_name: &str, content: &[u8], unix_mode: Option<u32>| {
            let p = dir.join(name);
            let f = File::create(&p).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let mut opts = SimpleFileOptions::default();
            if let Some(m) = unix_mode {
                opts = opts.unix_permissions(m);
            }
            zw.start_file(entry_name, opts).unwrap();
            zw.write_all(content).unwrap();
            zw.finish().unwrap();
            p
        };

        // 1. Safe ZIP extracts cleanly
        let good = make_zip("good.zip", "NemSimCoach.exe", b"MZ_GOOD_BIN", Some(0o100755));
        let out_good = dir.join("out_good");
        let extracted = extract_zip_safely(&good, &out_good, 1024 * 1024, &cancel).unwrap();
        assert_eq!(extracted, 11);
        assert_eq!(
            fs::read(out_good.join("NemSimCoach.exe")).unwrap(),
            b"MZ_GOOD_BIN"
        );

        // 2. Zip-slip (`../evil.exe`) rejected
        let slip = make_zip("slip.zip", "../evil.exe", b"bad", None);
        assert!(extract_zip_safely(&slip, &dir.join("out_slip"), 1024, &cancel).is_err());

        // 3. Backslash traversal (`..\evil.exe` and `sub\..\..\evil.exe`) rejected
        let bslash1 = make_zip("bslash1.zip", r"..\evil.exe", b"bad", None);
        assert!(extract_zip_safely(&bslash1, &dir.join("out_bs1"), 1024, &cancel).is_err());
        let bslash2 = make_zip("bslash2.zip", r"sub\..\..\evil.exe", b"bad", None);
        assert!(extract_zip_safely(&bslash2, &dir.join("out_bs2"), 1024, &cancel).is_err());

        // 4. Absolute paths (`/etc/passwd`) and drive prefixes (`C:/evil.exe`) rejected
        let abs = make_zip("abs.zip", "/etc/passwd", b"bad", None);
        assert!(extract_zip_safely(&abs, &dir.join("out_abs"), 1024, &cancel).is_err());
        let drive = make_zip("drive.zip", "C:/evil.exe", b"bad", None);
        assert!(extract_zip_safely(&drive, &dir.join("out_drive"), 1024, &cancel).is_err());

        // 5. Unix symlink (`0o120777`) rejected
        let sym = dir.join("symlink.zip");
        {
            let f = File::create(&sym).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            zw.add_symlink(
                "NemSimCoach.exe",
                "/etc/passwd",
                SimpleFileOptions::default().unix_permissions(0o777),
            )
            .unwrap();
            zw.finish().unwrap();
        }
        assert!(extract_zip_safely(&sym, &dir.join("out_sym"), 1024, &cancel).is_err());

        // 6. Oversize extraction rejected
        let big = make_zip("big.zip", "NemSimCoach.exe", &[b'X'; 2048], None);
        assert!(extract_zip_safely(&big, &dir.join("out_big"), 1024, &cancel).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_swap_updates_exe_and_sibling_simcoach_and_cleans_old_binaries() {
        let dir = unique_test_dir("nem_sim_coach_win_swap_test");
        let install_dir = dir.join("install");
        let staged_dir = dir.join("staged");
        fs::create_dir_all(&install_dir).unwrap();
        fs::create_dir_all(&staged_dir).unwrap();

        let cur_exe = install_dir.join("NemSimCoach.exe");
        let cur_cli = install_dir.join("simcoach.exe");
        fs::write(&cur_exe, b"OLD_GUI_V030").unwrap();
        fs::write(&cur_cli, b"OLD_CLI_V030").unwrap();

        fs::write(staged_dir.join("NemSimCoach.exe"), b"NEW_GUI_V040").unwrap();
        fs::write(staged_dir.join("simcoach.exe"), b"NEW_CLI_V040").unwrap();

        // Swap both NemSimCoach.exe and sibling simcoach.exe
        let res = apply_windows_swap(&cur_exe, &staged_dir).unwrap();
        assert!(res.cli_swapped);
        assert_eq!(fs::read(&cur_exe).unwrap(), b"NEW_GUI_V040");
        assert_eq!(fs::read(&cur_cli).unwrap(), b"NEW_CLI_V040");
        assert_eq!(
            fs::read(install_dir.join("NemSimCoach.exe.old")).unwrap(),
            b"OLD_GUI_V030"
        );
        assert_eq!(
            fs::read(install_dir.join("simcoach.exe.old")).unwrap(),
            b"OLD_CLI_V030"
        );

        // Startup cleanup removes both .old files silently
        cleanup_stale_old_binaries_at(&cur_exe);
        assert!(!install_dir.join("NemSimCoach.exe.old").exists());
        assert!(!install_dir.join("simcoach.exe.old").exists());
        assert_eq!(fs::read(&cur_exe).unwrap(), b"NEW_GUI_V040");
        assert_eq!(fs::read(&cur_cli).unwrap(), b"NEW_CLI_V040");

        // Swap works when sibling simcoach.exe is NOT present
        fs::remove_file(&cur_cli).unwrap();
        fs::write(staged_dir.join("NemSimCoach.exe"), b"NEW_GUI_V041").unwrap();
        let res2 = apply_windows_swap(&cur_exe, &staged_dir).unwrap();
        assert!(!res2.cli_swapped);
        assert_eq!(fs::read(&cur_exe).unwrap(), b"NEW_GUI_V041");
        assert!(!cur_cli.exists());

        // Rollback restores previous binary
        rollback_windows_swap(&res2).unwrap();
        assert_eq!(fs::read(&cur_exe).unwrap(), b"NEW_GUI_V040");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn active_sim_guard_pauses_in_ready_state_instead_of_restarting() {
        let release = ReleaseInfo {
            version: SemVer::parse_strict("0.4.0").unwrap(),
            tag: "v0.4.0".into(),
            summary: "Auto-updater".into(),
            asset_name: "Nem-Sim-Coach-v0.4.0-windows-x64.zip".into(),
            asset_url: "https://github.com/Nemreaper/Nem-Sim-Coach/releases/download/v0.4.0/Nem-Sim-Coach-v0.4.0-windows-x64.zip".into(),
            checksums_url: Some("https://github.com/Nemreaper/Nem-Sim-Coach/releases/download/v0.4.0/SHA256SUMS.txt".into()),
            release_notes_url: "https://github.com/Nemreaper/Nem-Sim-Coach/releases/tag/v0.4.0".into(),
        };
        let staged = PathBuf::from("/tmp/fake-staged-update");

        // When a local sim is running, controller MUST pause in ReadyToApply and return false.
        let mut ctrl = UpdaterController::default();
        let apply_now = ctrl.handle_verified_ready(release.clone(), staged.clone(), true);
        assert!(!apply_now, "must not auto-restart while local sim is running");
        assert!(ctrl.drawer_open);
        assert!(matches!(
            ctrl.phase,
            UpdatePhase::ReadyToApply {
                paused_for_sim: true,
                ..
            }
        ));
        assert_eq!(ctrl.top_bar_pill_text().as_deref(), Some("Update v0.4.0"));

        // When NO local sim is running, controller allows immediate apply.
        let mut ctrl_idle = UpdaterController::default();
        let apply_idle = ctrl_idle.handle_verified_ready(release, staged, false);
        assert!(apply_idle);
        assert!(matches!(
            ctrl_idle.phase,
            UpdatePhase::ReadyToApply {
                paused_for_sim: false,
                ..
            }
        ));
    }

    #[test]
    fn macos_bundle_and_translocation_detection() {
        let normal = Path::new("/Applications/Nem Sim Coach.app/Contents/MacOS/NemSimCoach");
        assert_eq!(
            detect_macos_app_bundle(normal).unwrap(),
            PathBuf::from("/Applications/Nem Sim Coach.app")
        );
        assert!(!is_macos_translocated(normal));

        let trans = Path::new(
            "/private/var/folders/xx/abc/T/AppTranslocation/1234-5678/d/Nem Sim Coach.app/Contents/MacOS/NemSimCoach",
        );
        assert_eq!(
            detect_macos_app_bundle(trans).unwrap(),
            PathBuf::from(
                "/private/var/folders/xx/abc/T/AppTranslocation/1234-5678/d/Nem Sim Coach.app"
            )
        );
        assert!(is_macos_translocated(trans));

        let non_bundle = Path::new("/Users/test/Nem-Sim-Coach/App/target/release/NemSimCoach");
        assert_eq!(detect_macos_app_bundle(non_bundle), None);
    }

    #[test]
    fn snooze_and_release_notes_url_safety_and_verbatim_copy() {
        let v040 = SemVer::parse_strict("0.4.0").unwrap();
        assert_eq!(copy::top_bar_pill(v040), "Update v0.4.0");
        assert_eq!(copy::up_to_date("0.3.0"), "Up to date (v0.3.0)");
        assert_eq!(copy::version_available(v040), "Version v0.4.0 is available.");
        assert_eq!(
            copy::updating_and_restarting(v040),
            "Updating to v0.4.0 and restarting…"
        );
        assert_eq!(
            copy::macos_finder_fallback(v040),
            "Downloaded and verified v0.4.0. Drag the new app into Applications to replace the old one."
        );

        let release = ReleaseInfo {
            version: v040,
            tag: "v0.4.0".into(),
            summary: String::new(),
            asset_name: "Nem-Sim-Coach-v0.4.0-windows-x64.zip".into(),
            asset_url: "https://github.com/Nemreaper/Nem-Sim-Coach/releases/download/v0.4.0/Nem-Sim-Coach-v0.4.0-windows-x64.zip".into(),
            checksums_url: None,
            release_notes_url: "https://github.com/Nemreaper/Nem-Sim-Coach/releases/tag/v0.4.0".into(),
        };
        let mut ctrl = UpdaterController::default();
        ctrl.phase = UpdatePhase::Available(release);
        assert_eq!(ctrl.top_bar_pill_text().as_deref(), Some("Update v0.4.0"));
        ctrl.snooze_current();
        assert_eq!(ctrl.top_bar_pill_text(), None);
        assert!(!ctrl.drawer_open);

        assert!(is_safe_release_notes_url(
            "https://github.com/Nemreaper/Nem-Sim-Coach/releases/tag/v0.4.0"
        ));
        assert!(!is_safe_release_notes_url(
            "https://github.com/Nemreaper/Nem-Sim-Coach/releases/tag/v0.4.0&calc.exe"
        ));
        assert!(!is_safe_release_notes_url("https://evil.com/releases/tag/v0.4.0"));
    }

    #[test]
    fn b1_short_read_timeout_retries_then_aborts_promptly_on_cancel_and_deadline() {
        // 1. Mock reader returning TimedOut & WouldBlock before data completes cleanly.
        struct SlowThenOkReader {
            timeouts_left: usize,
            payload: &'static [u8],
            sent: bool,
        }
        impl Read for SlowThenOkReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.timeouts_left > 0 {
                    self.timeouts_left -= 1;
                    let kind = if self.timeouts_left % 2 == 0 {
                        io::ErrorKind::TimedOut
                    } else {
                        io::ErrorKind::WouldBlock
                    };
                    return Err(io::Error::new(kind, "socket slice timed out"));
                }
                if self.sent {
                    return Ok(0);
                }
                self.sent = true;
                let n = self.payload.len().min(buf.len());
                buf[..n].copy_from_slice(&self.payload[..n]);
                Ok(n)
            }
        }

        let cancel = AtomicBool::new(false);
        let mut reader = SlowThenOkReader {
            timeouts_left: 3,
            payload: b"hello-updater",
            sent: false,
        };
        let mut out = Vec::new();
        let n = read_stream_with_cancel_and_deadline(
            &mut reader,
            &mut out,
            1024,
            Some(13),
            &cancel,
            Instant::now() + Duration::from_secs(5),
            |_, _| {},
        )
        .unwrap();
        assert_eq!(n, 13);
        assert_eq!(out, b"hello-updater");

        // 2. Stalled reader returning TimedOut aborts promptly once cancel flips true.
        struct StalledCancelReader {
            cancel: Arc<AtomicBool>,
            reads: usize,
        }
        impl Read for StalledCancelReader {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                self.reads += 1;
                if self.reads == 2 {
                    self.cancel.store(true, Ordering::Relaxed);
                }
                Err(io::Error::new(io::ErrorKind::TimedOut, "stalled read"))
            }
        }

        let cancel_arc = Arc::new(AtomicBool::new(false));
        let mut stalled = StalledCancelReader {
            cancel: cancel_arc.clone(),
            reads: 0,
        };
        let mut sink = Vec::new();
        let res = read_stream_with_cancel_and_deadline(
            &mut stalled,
            &mut sink,
            1024,
            None,
            &cancel_arc,
            Instant::now() + Duration::from_secs(30),
            |_, _| {},
        );
        assert!(matches!(res, Err(FetchError::Cancelled)));
        assert_eq!(stalled.reads, 2, "must abort immediately after cancel flips");

        // 3. Stalled reader past overall deadline returns transport timeout.
        let mut expired = StalledCancelReader {
            cancel: Arc::new(AtomicBool::new(false)),
            reads: 0,
        };
        let res_deadline = read_stream_with_cancel_and_deadline(
            &mut expired,
            &mut sink,
            1024,
            None,
            &AtomicBool::new(false),
            Instant::now() - Duration::from_millis(1),
            |_, _| {},
        );
        assert!(matches!(res_deadline, Err(FetchError::Transport(_))));
        assert_eq!(expired.reads, 0);

        // 4. ureq PerRead timeout is retryable while RecvBody timeout is fatal.
        let per_read_io = io::Error::other(ureq::Error::Timeout(ureq::Timeout::PerRead));
        let recv_body_io = io::Error::other(ureq::Error::Timeout(ureq::Timeout::RecvBody));
        assert!(is_retryable_read_timeout(&per_read_io));
        assert!(!is_retryable_read_timeout(&recv_body_io));
    }

    #[test]
    fn b2_whole_manifest_rejects_malformed_and_duplicate_any_asset() {
        let h1 = sha256_hex_bytes(b"win-payload");
        let h2 = sha256_hex_bytes(b"mac-payload");
        let h3 = sha256_hex_bytes(b"other-payload");
        let win = "Nem-Sim-Coach-v0.4.0-windows-x64.zip";
        let mac = "Nem-Sim-Coach-v0.4.0-macos-universal.zip";

        // Valid multi-asset manifest succeeds.
        let valid = format!("{h1}  {win}\n{h2}  {mac}\n");
        assert_eq!(parse_sha256sums(&valid, win).unwrap(), h1);

        // Malformed line AFTER valid target line must reject the entire manifest.
        let malformed_after = format!("{h1}  {win}\nnot-a-valid-line\n");
        assert!(parse_sha256sums(&malformed_after, win).is_err());

        // Malformed filename (whitespace / traversal / colon) on non-target asset rejected.
        for bad_name in ["bad name.zip", "../escape.zip", "C:evil.zip", ".."] {
            let bad_manifest = format!("{h1}  {win}\n{h2}  {bad_name}\n");
            assert!(
                parse_sha256sums(&bad_manifest, win).is_err(),
                "expected rejection for non-target filename '{bad_name}'"
            );
        }

        // Duplicate target filename (identical & conflicting) rejected.
        let dup_target_same = format!("{h1}  {win}\n{h1}  {win}\n");
        let dup_target_diff = format!("{h1}  {win}\n{h3}  {win}\n");
        assert!(parse_sha256sums(&dup_target_same, win).is_err());
        assert!(parse_sha256sums(&dup_target_diff, win).is_err());

        // Duplicate NON-target filename (identical & conflicting) MUST reject whole manifest.
        let dup_other_same = format!("{h1}  {win}\n{h2}  {mac}\n{h2}  {mac}\n");
        let dup_other_diff = format!("{h1}  {win}\n{h2}  {mac}\n{h3}  {mac}\n");
        assert!(
            parse_sha256sums(&dup_other_same, win).is_err(),
            "identical duplicate of non-target asset must be rejected"
        );
        assert!(
            parse_sha256sums(&dup_other_diff, win).is_err(),
            "conflicting duplicate of non-target asset must be rejected"
        );
    }

    #[test]
    fn b3_zero_filesystem_side_effects_before_sha256_passes() {
        let parent = unique_test_dir("nem_sim_coach_b3_zero_fs");
        let fresh_app_data = parent.join("fresh_app_data");
        assert!(!fresh_app_data.exists());

        // Build an in-memory valid release ZIP.
        let mut zip_buf = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut zip_buf);
            zw.start_file("NemSimCoach.exe", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"MZ_VERIFIED_BYTES").unwrap();
            zw.finish().unwrap();
        }
        let zip_bytes = zip_buf.into_inner();
        let good_hash = sha256_hex_bytes(&zip_bytes);
        let wrong_hash = sha256_hex_bytes(b"tampered");
        let asset = "Nem-Sim-Coach-v0.4.0-windows-x64.zip";
        let cancel = AtomicBool::new(false);

        // 1. Malformed manifest -> zero fs side effects.
        let bad_manifest = "garbage line\n";
        assert!(matches!(
            verify_and_stage_zip_bytes(&fresh_app_data, bad_manifest, asset, &zip_bytes, false, &cancel),
            Err(StageError::Checksum(_))
        ));
        assert!(!fresh_app_data.exists(), "app_data must not be created on manifest error");
        assert!(!fresh_app_data.join("updates").exists());

        // 2. Missing entry -> zero fs side effects.
        let missing_manifest = format!("{good_hash}  Nem-Sim-Coach-v0.4.0-macos-universal.zip\n");
        assert!(matches!(
            verify_and_stage_zip_bytes(&fresh_app_data, &missing_manifest, asset, &zip_bytes, false, &cancel),
            Err(StageError::Checksum(_))
        ));
        assert!(!fresh_app_data.exists(), "app_data must not be created on missing entry");

        // 3. Checksum mismatch -> zero fs side effects.
        let mismatch_manifest = format!("{wrong_hash}  {asset}\n");
        assert!(matches!(
            verify_and_stage_zip_bytes(&fresh_app_data, &mismatch_manifest, asset, &zip_bytes, false, &cancel),
            Err(StageError::Checksum(_))
        ));
        assert!(!fresh_app_data.exists(), "app_data must not be created on checksum mismatch");

        // 4. Valid manifest + matching SHA-256 -> creates PID-scoped staging dir & extracts cleanly.
        let good_manifest = format!("{good_hash}  {asset}\n");
        let extracted = verify_and_stage_zip_bytes(
            &fresh_app_data,
            &good_manifest,
            asset,
            &zip_bytes,
            false,
            &cancel,
        )
        .unwrap();
        assert_eq!(
            fs::read(extracted.join("NemSimCoach.exe")).unwrap(),
            b"MZ_VERIFIED_BYTES"
        );
        let staging_root = extracted.parent().unwrap();
        let staging_name = staging_root.file_name().unwrap().to_str().unwrap();
        let (parsed_pid, _) = parse_staging_dir_name(staging_name).unwrap();
        assert_eq!(parsed_pid, std::process::id());

        let _ = fs::remove_dir_all(&parent);
    }

    #[test]
    fn b4_windows_dual_binary_swap_and_checked_rollback_error_propagation() {
        let dir = unique_test_dir("nem_sim_coach_b4_win_rb");
        let install_dir = dir.join("install");
        let staged_root = dir.join(".staging-1234-1000");
        let staged_dir = staged_root.join("extracted");
        fs::create_dir_all(&install_dir).unwrap();
        fs::create_dir_all(&staged_dir).unwrap();

        let cur_exe = install_dir.join("NemSimCoach.exe");
        let cur_cli = install_dir.join("simcoach.exe");
        fs::write(&cur_exe, b"OLD_GUI").unwrap();
        fs::write(&cur_cli, b"OLD_CLI").unwrap();
        fs::write(staged_dir.join("NemSimCoach.exe"), b"NEW_GUI").unwrap();
        fs::write(staged_dir.join("simcoach.exe"), b"NEW_CLI").unwrap();

        // 1. Failure installing new simcoach.exe cleanly rolls back BOTH binaries.
        let mut call_idx = 0usize;
        let err = apply_windows_swap_with_replacer(&cur_exe, &staged_dir, |src, dst| {
            call_idx += 1;
            if call_idx == 4 {
                return Err("injected simcoach install failure".into());
            }
            engine_mgr::atomic_replace_file(src, dst)
        })
        .unwrap_err();
        assert!(err.contains("install new simcoach.exe"), "{err}");
        assert!(err.contains("rolled back cleanly"), "{err}");
        assert_eq!(fs::read(&cur_exe).unwrap(), b"OLD_GUI");
        assert_eq!(fs::read(&cur_cli).unwrap(), b"OLD_CLI");

        // 2. Failure during simcoach.exe rollback STILL rolls back NemSimCoach.exe AND surfaces rollback error.
        let mut step = 0usize;
        let err_rb = apply_windows_swap_with_replacer(&cur_exe, &staged_dir, |src, dst| {
            step += 1;
            // Step 4: installing new simcoach.exe fails; Step 5: restoring simcoach.exe.old fails.
            if step == 4 {
                return Err("injected simcoach install failure".into());
            }
            if step == 5 {
                return Err("injected simcoach rollback failure".into());
            }
            engine_mgr::atomic_replace_file(src, dst)
        })
        .unwrap_err();
        assert!(err_rb.contains("rollback failed"), "{err_rb}");
        assert!(err_rb.contains("injected simcoach rollback failure"), "{err_rb}");
        assert_eq!(
            fs::read(&cur_exe).unwrap(),
            b"OLD_GUI",
            "NemSimCoach.exe must still be rolled back even when simcoach.exe rollback fails"
        );
        // Restore simcoach.exe fixture for next subtest.
        fs::write(&cur_cli, b"OLD_CLI").unwrap();
        let _ = fs::remove_file(install_dir.join("simcoach.exe.old"));

        // 3. Relaunch spawn failure rolls back BOTH NemSimCoach.exe and simcoach.exe and keeps staged_dir.
        let spawn_err = apply_windows_update_with_spawner(&cur_exe, &staged_dir, |_exe| {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "spawn blocked"))
        })
        .unwrap_err();
        assert!(spawn_err.contains("relaunch updated NemSimCoach.exe"), "{spawn_err}");
        assert!(spawn_err.contains("rolled back cleanly"), "{spawn_err}");
        assert_eq!(fs::read(&cur_exe).unwrap(), b"OLD_GUI");
        assert_eq!(fs::read(&cur_cli).unwrap(), b"OLD_CLI");
        assert!(staged_dir.exists(), "staged_dir must remain for Retry on relaunch error");

        // 4. rollback_windows_swap_with_replacer surfaces failure details instead of discarding them.
        let swap = apply_windows_swap(&cur_exe, &staged_dir).unwrap();
        let rb_err = rollback_windows_swap_with_replacer(&swap, |_src, _dst| {
            Err("disk full during rollback".into())
        })
        .unwrap_err();
        assert!(rb_err.contains("simcoach.exe"), "{rb_err}");
        assert!(rb_err.contains("NemSimCoach.exe"), "{rb_err}");
        assert!(rb_err.contains("disk full during rollback"), "{rb_err}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn b5_macos_bundle_info_plist_validation_and_relaunch_rollback() {
        let dir = unique_test_dir("nem_sim_coach_b5_macos");
        let staged_root = dir.join(".staging-999-1000");
        let staged_dir = staged_root.join("extracted");
        let staged_app = staged_dir.join("Nem Sim Coach.app");
        let staged_macos = staged_app.join("Contents").join("MacOS");
        fs::create_dir_all(&staged_macos).unwrap();
        fs::write(staged_macos.join("NemSimCoach"), b"NEW_MAC_BIN").unwrap();

        // 1. Missing Contents/Info.plist MUST be rejected.
        let err = validate_macos_staged_bundle(&staged_dir).unwrap_err();
        assert!(err.contains("Contents/Info.plist"), "{err}");

        // 2. With both Contents/MacOS/NemSimCoach and Contents/Info.plist present, validation passes.
        fs::write(
            staged_app.join("Contents").join("Info.plist"),
            b"<plist>NEW_V040</plist>",
        )
        .unwrap();
        assert_eq!(validate_macos_staged_bundle(&staged_dir).unwrap(), staged_app);

        // Set up an installed bundle to replace.
        let apps_dir = dir.join("Applications");
        let live_bundle = apps_dir.join("Nem Sim Coach.app");
        fs::create_dir_all(live_bundle.join("Contents").join("MacOS")).unwrap();
        fs::write(
            live_bundle.join("Contents").join("MacOS").join("NemSimCoach"),
            b"OLD_MAC_BIN",
        )
        .unwrap();
        fs::write(
            live_bundle.join("Contents").join("Info.plist"),
            b"<plist>OLD_V030</plist>",
        )
        .unwrap();

        let backup_bundle = apps_dir.join(format!(".Nem Sim Coach.app.old-{}", std::process::id()));

        // 3. Non-zero `open -n` exit keeps backup intact during launch, then rolls back cleanly.
        let mut backup_existed_during_launch = false;
        let launch_fail = apply_macos_bundle_swap_and_launch(
            &live_bundle,
            &staged_app,
            &staged_dir,
            |_b| {
                backup_existed_during_launch = backup_bundle.is_dir();
                Err("open -n exited with status exit code: 1".into())
            },
        )
        .unwrap_err();
        assert!(
            backup_existed_during_launch,
            "backup .app MUST remain intact until open exits 0"
        );
        match launch_fail {
            MacSwapError::Other(msg) => {
                assert!(msg.contains("rolled back cleanly"), "{msg}");
            }
            other => panic!("expected MacSwapError::Other, got {other:?}"),
        }
        assert_eq!(
            fs::read(live_bundle.join("Contents").join("MacOS").join("NemSimCoach")).unwrap(),
            b"OLD_MAC_BIN"
        );
        assert!(!backup_bundle.exists());
        assert!(staged_dir.exists(), "staged_dir retained on launch failure");

        // 4. Launch failure where backup cannot be restored surfaces rollback error details.
        let rb_fail = apply_macos_bundle_swap_and_launch(
            &live_bundle,
            &staged_app,
            &staged_dir,
            |_b| {
                // Simulate backup disappearing before rollback.
                fs::remove_dir_all(&backup_bundle).unwrap();
                Err("spawn open -n: ENOENT".into())
            },
        )
        .unwrap_err();
        match rb_fail {
            MacSwapError::Other(msg) => {
                assert!(msg.contains("rollback failed"), "{msg}");
            }
            other => panic!("expected MacSwapError::Other, got {other:?}"),
        }

        // Restore live bundle for success check.
        fs::create_dir_all(live_bundle.join("Contents").join("MacOS")).unwrap();
        fs::write(
            live_bundle.join("Contents").join("MacOS").join("NemSimCoach"),
            b"OLD_MAC_BIN",
        )
        .unwrap();

        // 5. `open -n` exit 0 removes backup .app and staging root and leaves new bundle installed.
        let mut backup_present_before_exit0 = false;
        apply_macos_bundle_swap_and_launch(&live_bundle, &staged_app, &staged_dir, |_b| {
            backup_present_before_exit0 = backup_bundle.is_dir();
            Ok(())
        })
        .unwrap();
        assert!(backup_present_before_exit0);
        assert!(!backup_bundle.exists(), "backup .app removed after open exits 0");
        assert!(!staged_root.exists(), "staging root removed after open exits 0");
        assert_eq!(
            fs::read(live_bundle.join("Contents").join("MacOS").join("NemSimCoach")).unwrap(),
            b"NEW_MAC_BIN"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn b6_background_apply_retained_staging_cleanup_and_pid_scoped_sweep() {
        let dir = unique_test_dir("nem_sim_coach_b6_bg_apply");
        let updates_dir = dir.join("updates");
        fs::create_dir_all(&updates_dir).unwrap();

        let release = ReleaseInfo {
            version: SemVer::parse_strict("0.4.0").unwrap(),
            tag: "v0.4.0".into(),
            summary: "Auto-updater".into(),
            asset_name: "Nem-Sim-Coach-v0.4.0-windows-x64.zip".into(),
            asset_url: "https://github.com/Nemreaper/Nem-Sim-Coach/releases/download/v0.4.0/Nem-Sim-Coach-v0.4.0-windows-x64.zip".into(),
            checksums_url: Some("https://github.com/Nemreaper/Nem-Sim-Coach/releases/download/v0.4.0/SHA256SUMS.txt".into()),
            release_notes_url: "https://github.com/Nemreaper/Nem-Sim-Coach/releases/tag/v0.4.0".into(),
        };

        // 1. Background apply failure retains staging dir, Retry re-applies off UI thread & succeeds.
        let staged_root = updates_dir.join(format!(".staging-{}-1000000", std::process::id()));
        let staged_dir = staged_root.join("extracted");
        fs::create_dir_all(&staged_dir).unwrap();

        let mut ctrl = UpdaterController::default();
        assert!(ctrl.handle_verified_ready(release.clone(), staged_dir.clone(), false));
        assert!(ctrl.can_start_apply());

        ctrl.start_apply_with(None, || {}, |_rel, _dir| {
            Err("temporary lock on target exe".into())
        });
        assert!(matches!(ctrl.phase, UpdatePhase::Applying { .. }));

        // Poll until background worker posts ApplyFailed.
        let deadline = Instant::now() + Duration::from_secs(5);
        while matches!(ctrl.phase, UpdatePhase::Applying { .. }) && Instant::now() < deadline {
            assert_eq!(ctrl.poll(false), UpdaterPollAction::None);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(matches!(
            ctrl.phase,
            UpdatePhase::Error {
                retry_staged_dir: Some(ref p),
                ..
            } if p == &staged_dir
        ));
        assert!(staged_root.exists(), "staging dir must be retained after apply error");
        assert!(ctrl.can_start_apply(), "Retry must be able to re-apply retained staging dir");

        // Retry on background thread succeeds -> CloseForRestart action.
        ctrl.start_apply_with(None, || {}, |_rel, dir| {
            cleanup_staging_dir_root(dir);
            Ok(ApplyOutcome::Restarting)
        });
        let mut action = UpdaterPollAction::None;
        let deadline2 = Instant::now() + Duration::from_secs(5);
        while action == UpdaterPollAction::None && Instant::now() < deadline2 {
            action = ctrl.poll(false);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            action,
            UpdaterPollAction::CloseForRestart {
                version: release.version
            }
        );
        assert!(!staged_root.exists());

        // 2. Dismissing an apply error cleans up its retained staging directory.
        let dismiss_root = updates_dir.join(format!(".staging-{}-2000000", std::process::id()));
        let dismiss_dir = dismiss_root.join("extracted");
        fs::create_dir_all(&dismiss_dir).unwrap();
        let mut ctrl2 = UpdaterController::default();
        ctrl2.last_known_release = Some(release.clone());
        ctrl2.phase = UpdatePhase::Error {
            message: copy::ERR_DOWNLOAD_FAILED.into(),
            details: Some("boom".into()),
            retry_release: Some(release.clone()),
            retry_staged_dir: Some(dismiss_dir),
            finder_fallback_path: None,
        };
        ctrl2.dismiss_error();
        assert!(
            !dismiss_root.exists(),
            "dismiss_error must clean up retained staging dir"
        );

        // 3. Dropping UpdaterController cleans up retained staging directory on app exit.
        let drop_root = updates_dir.join(format!(".staging-{}-3000000", std::process::id()));
        let drop_dir = drop_root.join("extracted");
        fs::create_dir_all(&drop_dir).unwrap();
        {
            let mut ctrl3 = UpdaterController::default();
            ctrl3.phase = UpdatePhase::Error {
                message: copy::ERR_DOWNLOAD_FAILED.into(),
                details: Some("boom".into()),
                retry_release: Some(release),
                retry_staged_dir: Some(drop_dir),
                finder_fallback_path: None,
            };
        }
        assert!(!drop_root.exists(), "Drop must clean up retained staging dir");

        // 4. PID + age-scoped startup sweep preserves live sibling & fresh dirs, removes stale dead dirs.
        let sweep_dir = dir.join("sweep_updates");
        fs::create_dir_all(&sweep_dir).unwrap();
        let now_ms: u128 = 1_750_000_000_000;
        let now = UNIX_EPOCH + Duration::from_millis(now_ms as u64);
        let max_age = Duration::from_secs(600); // 10 min

        let own_pid = 1000u32;
        let alive_sibling_pid = 2000u32;
        let dead_pid = 3000u32;

        let own_old = sweep_dir.join(format!(".staging-{own_pid}-{}", now_ms - 3_600_000));
        let sibling_old =
            sweep_dir.join(format!(".staging-{alive_sibling_pid}-{}", now_ms - 3_600_000));
        let dead_fresh = sweep_dir.join(format!(".staging-{dead_pid}-{}", now_ms - 30_000));
        let dead_stale = sweep_dir.join(format!(".staging-{dead_pid}-{}", now_ms - 3_600_000));
        let finder_fallback = sweep_dir.join("v0.4.0");

        for p in [&own_old, &sibling_old, &dead_fresh, &dead_stale, &finder_fallback] {
            fs::create_dir_all(p).unwrap();
        }

        cleanup_stale_staging_dirs_in(&sweep_dir, own_pid, now, max_age, |pid| {
            pid == alive_sibling_pid
        });

        assert!(own_old.exists(), "own PID staging dir must be preserved");
        assert!(
            sibling_old.exists(),
            "active sibling instance staging dir must NEVER be deleted"
        );
        assert!(
            dead_fresh.exists(),
            "fresh dead-PID staging dir below max_age must be preserved"
        );
        assert!(
            !dead_stale.exists(),
            "stale dead-PID staging dir older than max_age must be swept"
        );
        assert!(
            finder_fallback.exists(),
            "non-staging directory must never be touched"
        );
        assert!(
            is_process_alive(std::process::id()),
            "current process PID must report alive"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn b2_strict_row_syntax_rejects_whitespace_only_and_extra_cr_allows_empty() {
        let h1 = sha256_hex_bytes(b"win-payload");
        let h2 = sha256_hex_bytes(b"mac-payload");
        let win = "Nem-Sim-Coach-v0.4.0-windows-x64.zip";
        let mac = "Nem-Sim-Coach-v0.4.0-macos-universal.zip";

        // Literally empty lines and standard single CRLF/LF endings are allowed.
        let with_empty_lines = format!("\n\n{h1}  {win}\n\n{h2}  {mac}\r\n\r\n");
        assert_eq!(parse_sha256sums(&with_empty_lines, win).unwrap(), h1);

        // Whitespace-only lines MUST be rejected.
        for ws_manifest in [
            format!("{h1}  {win}\n   \n"),
            format!("{h1}  {win}\n\t\n"),
            format!("   \n{h1}  {win}\n"),
            "   ".to_string(),
        ] {
            assert!(
                parse_sha256sums(&ws_manifest, win).is_err(),
                "whitespace-only line must be rejected: {ws_manifest:?}"
            );
        }

        // Extra carriage returns (`...\r\r\n` or bare `\r` lines) MUST be rejected.
        for cr_manifest in [
            format!("{h1}  {win}\r\r\n"),
            format!("{h1}  {win}\n{h2}  {mac}\r\r\n"),
            format!("{h1}  {win}\n\r\r\n"),
        ] {
            assert!(
                parse_sha256sums(&cr_manifest, win).is_err(),
                "extra CR must be rejected: {cr_manifest:?}"
            );
        }
    }

    #[test]
    fn b4_windows_retry_preserves_old_backup_when_live_binary_missing() {
        let dir = unique_test_dir("nem_sim_coach_b4_retry_backup");
        let install_dir = dir.join("install");
        let staged_dir = dir.join("staged");
        fs::create_dir_all(&install_dir).unwrap();
        fs::create_dir_all(&staged_dir).unwrap();

        let cur_exe = install_dir.join("NemSimCoach.exe");
        let old_exe = install_dir.join("NemSimCoach.exe.old");
        let cur_cli = install_dir.join("simcoach.exe");
        let old_cli = install_dir.join("simcoach.exe.old");
        fs::write(staged_dir.join("NemSimCoach.exe"), b"NEW_GUI").unwrap();
        fs::write(staged_dir.join("simcoach.exe"), b"NEW_CLI").unwrap();

        // 1. Live NemSimCoach.exe missing while NemSimCoach.exe.old exists -> abort & preserve .old.
        fs::write(&old_exe, b"ONLY_WORKING_GUI").unwrap();
        let err = apply_windows_swap(&cur_exe, &staged_dir).unwrap_err();
        assert!(err.contains("preserving backup"), "{err}");
        assert_eq!(fs::read(&old_exe).unwrap(), b"ONLY_WORKING_GUI");
        assert!(!cur_exe.exists());

        // 2. Live NemSimCoach.exe present, sibling simcoach.exe missing while simcoach.exe.old exists
        //    -> abort before touching either binary & preserve simcoach.exe.old.
        fs::remove_file(&old_exe).unwrap();
        fs::write(&cur_exe, b"LIVE_GUI").unwrap();
        fs::write(&old_cli, b"ONLY_WORKING_CLI").unwrap();
        let err_cli = apply_windows_swap(&cur_exe, &staged_dir).unwrap_err();
        assert!(err_cli.contains("preserving backup"), "{err_cli}");
        assert_eq!(fs::read(&old_cli).unwrap(), b"ONLY_WORKING_CLI");
        assert_eq!(fs::read(&cur_exe).unwrap(), b"LIVE_GUI");
        assert!(!cur_cli.exists());
        assert!(!old_exe.exists());

        // Startup cleanup also preserves simcoach.exe.old while simcoach.exe is missing.
        cleanup_stale_old_binaries_at(&cur_exe);
        assert_eq!(fs::read(&old_cli).unwrap(), b"ONLY_WORKING_CLI");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn b5_macos_bundle_parent_symlink_checks_and_retry_backup_guard() {
        let dir = unique_test_dir("nem_sim_coach_b5_retry_and_symlinks");
        let staged_root = dir.join(".staging-888-1000");
        let staged_dir = staged_root.join("extracted");
        let staged_app = staged_dir.join("Nem Sim Coach.app");
        let staged_macos = staged_app.join("Contents").join("MacOS");
        fs::create_dir_all(&staged_macos).unwrap();
        fs::write(staged_macos.join("NemSimCoach"), b"NEW_MAC_BIN").unwrap();
        fs::write(
            staged_app.join("Contents").join("Info.plist"),
            b"<plist>NEW</plist>",
        )
        .unwrap();

        // 1. Retry backup preservation guard: live bundle missing while backup exists -> abort & preserve backup.
        let apps_dir = dir.join("Applications");
        fs::create_dir_all(&apps_dir).unwrap();
        let live_bundle = apps_dir.join("Nem Sim Coach.app");
        let backup_bundle = apps_dir.join(format!(".Nem Sim Coach.app.old-{}", std::process::id()));
        fs::create_dir_all(backup_bundle.join("Contents").join("MacOS")).unwrap();
        fs::write(
            backup_bundle
                .join("Contents")
                .join("MacOS")
                .join("NemSimCoach"),
            b"ONLY_WORKING_MAC_BIN",
        )
        .unwrap();

        let err = apply_macos_bundle_swap_and_launch(&live_bundle, &staged_app, &staged_dir, |_| {
            panic!("launch_open must not run when live bundle is missing and backup exists")
        })
        .unwrap_err();
        match err {
            MacSwapError::Other(msg) => assert!(msg.contains("preserving backup"), "{msg}"),
            other => panic!("expected MacSwapError::Other, got {other:?}"),
        }
        assert_eq!(
            fs::read(
                backup_bundle
                    .join("Contents")
                    .join("MacOS")
                    .join("NemSimCoach")
            )
            .unwrap(),
            b"ONLY_WORKING_MAC_BIN"
        );
        assert!(!live_bundle.exists());

        // 2. Non-directory Contents / Contents/MacOS must be rejected.
        let bad_contents_root = dir.join("bad_contents");
        fs::create_dir_all(bad_contents_root.join("Nem Sim Coach.app")).unwrap();
        fs::write(bad_contents_root.join("Nem Sim Coach.app").join("Contents"), b"not-a-dir")
            .unwrap();
        assert!(validate_macos_staged_bundle(&bad_contents_root).is_err());

        let bad_macos_root = dir.join("bad_macos");
        fs::create_dir_all(bad_macos_root.join("Nem Sim Coach.app").join("Contents")).unwrap();
        fs::write(
            bad_macos_root
                .join("Nem Sim Coach.app")
                .join("Contents")
                .join("Info.plist"),
            b"<plist/>",
        )
        .unwrap();
        fs::write(
            bad_macos_root
                .join("Nem Sim Coach.app")
                .join("Contents")
                .join("MacOS"),
            b"not-a-dir",
        )
        .unwrap();
        assert!(validate_macos_staged_bundle(&bad_macos_root).is_err());

        // 3. Symlink at any level (bundle root, Contents, Contents/MacOS, Info.plist, NemSimCoach) rejected.
        let make_dir_symlink = |target: &Path, link: &Path| -> io::Result<()> {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(target, link)
            }
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_dir(target, link)
            }
        };
        let make_file_symlink = |target: &Path, link: &Path| -> io::Result<()> {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(target, link)
            }
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_file(target, link)
            }
        };

        let real_contents = dir.join("real_contents");
        fs::create_dir_all(real_contents.join("MacOS")).unwrap();
        fs::write(real_contents.join("Info.plist"), b"<plist/>").unwrap();
        fs::write(real_contents.join("MacOS").join("NemSimCoach"), b"BIN").unwrap();

        // 3a. Symlinked Contents directory.
        let sym_contents_stage = dir.join("sym_contents_stage");
        fs::create_dir_all(sym_contents_stage.join("Nem Sim Coach.app")).unwrap();
        if make_dir_symlink(
            &real_contents,
            &sym_contents_stage.join("Nem Sim Coach.app").join("Contents"),
        )
        .is_ok()
        {
            let e = validate_macos_staged_bundle(&sym_contents_stage).unwrap_err();
            assert!(e.contains("Contents"), "{e}");

            // 3b. Symlinked Contents/MacOS directory.
            let sym_macos_stage = dir.join("sym_macos_stage");
            fs::create_dir_all(sym_macos_stage.join("Nem Sim Coach.app").join("Contents")).unwrap();
            fs::write(
                sym_macos_stage
                    .join("Nem Sim Coach.app")
                    .join("Contents")
                    .join("Info.plist"),
                b"<plist/>",
            )
            .unwrap();
            make_dir_symlink(
                &real_contents.join("MacOS"),
                &sym_macos_stage
                    .join("Nem Sim Coach.app")
                    .join("Contents")
                    .join("MacOS"),
            )
            .unwrap();
            let e = validate_macos_staged_bundle(&sym_macos_stage).unwrap_err();
            assert!(e.contains("Contents/MacOS"), "{e}");

            // 3c. Symlinked bundle root.
            let sym_root_stage = dir.join("sym_root_stage");
            fs::create_dir_all(&sym_root_stage).unwrap();
            make_dir_symlink(&staged_app, &sym_root_stage.join("Nem Sim Coach.app")).unwrap();
            let e = validate_macos_staged_bundle(&sym_root_stage).unwrap_err();
            assert!(e.contains("Nem Sim Coach.app"), "{e}");

            // 3d. Symlinked Info.plist and main executable.
            let sym_plist_stage = dir.join("sym_plist_stage");
            fs::create_dir_all(
                sym_plist_stage
                    .join("Nem Sim Coach.app")
                    .join("Contents")
                    .join("MacOS"),
            )
            .unwrap();
            fs::write(
                sym_plist_stage
                    .join("Nem Sim Coach.app")
                    .join("Contents")
                    .join("MacOS")
                    .join("NemSimCoach"),
                b"BIN",
            )
            .unwrap();
            if make_file_symlink(
                &real_contents.join("Info.plist"),
                &sym_plist_stage
                    .join("Nem Sim Coach.app")
                    .join("Contents")
                    .join("Info.plist"),
            )
            .is_ok()
            {
                let e = validate_macos_staged_bundle(&sym_plist_stage).unwrap_err();
                assert!(e.contains("Info.plist"), "{e}");
            }

            let sym_bin_stage = dir.join("sym_bin_stage");
            fs::create_dir_all(
                sym_bin_stage
                    .join("Nem Sim Coach.app")
                    .join("Contents")
                    .join("MacOS"),
            )
            .unwrap();
            fs::write(
                sym_bin_stage
                    .join("Nem Sim Coach.app")
                    .join("Contents")
                    .join("Info.plist"),
                b"<plist/>",
            )
            .unwrap();
            if make_file_symlink(
                &real_contents.join("MacOS").join("NemSimCoach"),
                &sym_bin_stage
                    .join("Nem Sim Coach.app")
                    .join("Contents")
                    .join("MacOS")
                    .join("NemSimCoach"),
            )
            .is_ok()
            {
                let e = validate_macos_staged_bundle(&sym_bin_stage).unwrap_err();
                assert!(e.contains("NemSimCoach"), "{e}");
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_gui_retry_refuses_when_live_and_backup_both_exist() {
        let dir = unique_test_dir("nem_sim_coach_gui_retry_refusal");
        let install_dir = dir.join("install");
        let staged_dir = dir.join("staged");
        fs::create_dir_all(&install_dir).unwrap();
        fs::create_dir_all(&staged_dir).unwrap();

        let cur_exe = install_dir.join("NemSimCoach.exe");
        let old_exe = install_dir.join("NemSimCoach.exe.old");
        fs::write(&cur_exe, b"LIVE_GUI").unwrap();
        fs::write(&old_exe, b"BACKUP_GUI").unwrap();
        fs::write(staged_dir.join("NemSimCoach.exe"), b"NEW_GUI").unwrap();

        let err = apply_windows_swap(&cur_exe, &staged_dir).unwrap_err();
        assert!(
            err.contains("refusing to overwrite existing backup"),
            "{err}"
        );
        assert!(
            err.contains("restore or remove it before retrying"),
            "{err}"
        );
        assert_eq!(fs::read(&cur_exe).unwrap(), b"LIVE_GUI");
        assert_eq!(fs::read(&old_exe).unwrap(), b"BACKUP_GUI");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_cli_retry_refuses_up_front_when_cli_live_and_backup_both_exist() {
        let dir = unique_test_dir("nem_sim_coach_cli_retry_refusal");
        let install_dir = dir.join("install");
        let staged_dir = dir.join("staged");
        fs::create_dir_all(&install_dir).unwrap();
        fs::create_dir_all(&staged_dir).unwrap();

        let cur_exe = install_dir.join("NemSimCoach.exe");
        let old_exe = install_dir.join("NemSimCoach.exe.old");
        let cur_cli = install_dir.join("simcoach.exe");
        let old_cli = install_dir.join("simcoach.exe.old");
        fs::write(&cur_exe, b"LIVE_GUI").unwrap();
        fs::write(&cur_cli, b"LIVE_CLI").unwrap();
        fs::write(&old_cli, b"BACKUP_CLI").unwrap();
        fs::write(staged_dir.join("NemSimCoach.exe"), b"NEW_GUI").unwrap();
        fs::write(staged_dir.join("simcoach.exe"), b"NEW_CLI").unwrap();

        let err = apply_windows_swap(&cur_exe, &staged_dir).unwrap_err();
        assert!(
            err.contains("refusing to overwrite existing backup"),
            "{err}"
        );
        assert!(
            err.contains("restore or remove it before retrying"),
            "{err}"
        );
        assert_eq!(fs::read(&cur_exe).unwrap(), b"LIVE_GUI");
        assert!(
            !old_exe.exists(),
            "GUI must not be partially swapped when CLI backup already exists"
        );
        assert_eq!(fs::read(&cur_cli).unwrap(), b"LIVE_CLI");
        assert_eq!(fs::read(&old_cli).unwrap(), b"BACKUP_CLI");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn macos_bundle_retry_refuses_when_live_and_backup_both_exist() {
        let dir = unique_test_dir("nem_sim_coach_macos_retry_refusal");
        let staged_root = dir.join(".staging-889-1000");
        let staged_dir = staged_root.join("extracted");
        let staged_app = staged_dir.join("Nem Sim Coach.app");
        let staged_macos = staged_app.join("Contents").join("MacOS");
        fs::create_dir_all(&staged_macos).unwrap();
        fs::write(staged_macos.join("NemSimCoach"), b"NEW_MAC_BIN").unwrap();
        fs::write(
            staged_app.join("Contents").join("Info.plist"),
            b"<plist>NEW</plist>",
        )
        .unwrap();

        let apps_dir = dir.join("Applications");
        let live_bundle = apps_dir.join("Nem Sim Coach.app");
        fs::create_dir_all(live_bundle.join("Contents").join("MacOS")).unwrap();
        fs::write(
            live_bundle.join("Contents").join("MacOS").join("NemSimCoach"),
            b"LIVE_MAC_BIN",
        )
        .unwrap();
        fs::write(
            live_bundle.join("Contents").join("Info.plist"),
            b"<plist>LIVE</plist>",
        )
        .unwrap();

        let backup_bundle = apps_dir.join(format!(".Nem Sim Coach.app.old-{}", std::process::id()));
        fs::create_dir_all(backup_bundle.join("Contents").join("MacOS")).unwrap();
        fs::write(
            backup_bundle
                .join("Contents")
                .join("MacOS")
                .join("NemSimCoach"),
            b"BACKUP_MAC_BIN",
        )
        .unwrap();

        let err = apply_macos_bundle_swap_and_launch(&live_bundle, &staged_app, &staged_dir, |_| {
            panic!("launch_open must not run when backup bundle already exists")
        })
        .unwrap_err();
        match err {
            MacSwapError::Other(msg) => {
                assert!(
                    msg.contains("refusing to remove existing backup bundle"),
                    "{msg}"
                );
                assert!(
                    msg.contains("restore or remove it before retrying"),
                    "{msg}"
                );
            }
            other => panic!("expected MacSwapError::Other, got {other:?}"),
        }
        assert_eq!(
            fs::read(live_bundle.join("Contents").join("MacOS").join("NemSimCoach")).unwrap(),
            b"LIVE_MAC_BIN"
        );
        assert_eq!(
            fs::read(
                backup_bundle
                    .join("Contents")
                    .join("MacOS")
                    .join("NemSimCoach")
            )
            .unwrap(),
            b"BACKUP_MAC_BIN"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
