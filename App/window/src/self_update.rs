#![forbid(unsafe_code)]
//! Standalone, UI-agnostic, pure-Rust Option A1 in-app self-updater shared verbatim across
//! `Nem-Blitz-Caller`, `Nem-PvP-Coach`, and `Nem-Sim-Coach`.
//!
//! Security & reliability guarantees:
//! - Strictly safe pure Rust with zero GUI framework or sibling-module imports.
//! - Dedicated two-tier asset download policy: strict hop-0 GitHub Release URL verification and
//!   bounded HTTPS redirect hops (max 5) to `github.com`, `objects.githubusercontent.com`, or
//!   `release-assets.githubusercontent.com`.
//! - Strict `SHA256SUMS.txt` verification + optional GitHub API `assets[].digest` cross-check,
//!   per-PID staging, and mandatory pre-extraction SHA-256 re-hash.
//! - Pure-Rust ZIP safety pre-validation (zip-slip, absolute/drive/backslash paths, escaping
//!   symlinks, entry cap, and actual-bytes 128 MiB decompression cap) + PE / Mach-O magic checks.
//! - Cross-platform Windows `.old` rename-swap (with lockstep companion binaries) and macOS
//!   same-volume `.app` bundle swap with retry backoff, `.old.<pid>` fallback, and full rollback.
//! - Exact-name-only startup cleanup (zero wildcard globbing) after an initial settle delay.

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::Deserialize;
use sha2::{Digest, Sha256};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use url::{Host, Url};
use zip::ZipArchive;

pub const MAX_SHA256SUMS_BYTES: u64 = 64 * 1024;
pub const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_DECOMPRESSED_BYTES: u64 = 128 * 1024 * 1024;
pub const MAX_ZIP_ENTRIES: usize = 512;
pub const MAX_ASSET_REDIRECT_HOPS: usize = 5;

pub const SHA256SUMS_TIMEOUT: Duration = Duration::from_secs(15);
pub const ARCHIVE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
pub const ARCHIVE_STALL_TIMEOUT: Duration = Duration::from_secs(15);
const SOCKET_IO_TIMEOUT: Duration = Duration::from_secs(2);
const STREAM_CHUNK_BYTES: usize = 16 * 1024;
const MAX_SYMLINK_TARGET_BYTES: u64 = 4096;

pub const ASSET_REDIRECT_ALLOWED_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];
pub const WRITE_PROBE_PREFIX: &str = ".nem-update-write-probe.";
pub const UPDATE_STAGING_DIR_NAME: &str = "update-staging";

// ------------------------------------------------------------------ Platform

/// Runtime OS classification, parameterized so Windows unit tests can exercise macOS and Linux
/// logic offline without `#[cfg]` dead zones.
#[allow(dead_code)] // Cross-platform variants constructed on each target OS and in offline tests
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetPlatform {
    Windows,
    MacOs,
    Other,
}

impl TargetPlatform {
    pub fn current() -> Self {
        #[cfg(windows)]
        {
            Self::Windows
        }
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            Self::Other
        }
    }
}

// ------------------------------------------------------------ Core contract

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelfUpdateConfig {
    pub repo_name: &'static str,
    #[allow(dead_code)] // Shared config metadata consumed by UI prompts across vendored crates
    pub app_display_name: &'static str,
    pub windows_zip_pattern: &'static str,
    pub macos_zip_pattern: &'static str,
    pub windows_primary_exe: &'static str,
    pub windows_companion_exes: &'static [&'static str],
    pub macos_app_bundle: &'static str,
    pub macos_primary_exe: &'static str,
    pub data_dir: PathBuf,
    pub user_agent: String,
    pub relaunch_args: Vec<String>,
}

impl SelfUpdateConfig {
    /// Expands the configured release ZIP filename pattern for `platform` and `version`.
    pub fn expected_asset_name(&self, platform: TargetPlatform, version: &str) -> Option<String> {
        let pattern = match platform {
            TargetPlatform::Windows => self.windows_zip_pattern,
            TargetPlatform::MacOs => self.macos_zip_pattern,
            TargetPlatform::Other => return None,
        };
        Some(pattern.replace("{version}", version))
    }

    /// Constructs the canonical hop-0 GitHub Release download URL for an exact release asset.
    pub fn hop0_asset_url(&self, version: &str, asset_name: &str) -> String {
        format!(
            "https://github.com/Nemreaper/{}/releases/download/v{version}/{asset_name}",
            self.repo_name
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub digest: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallCapability {
    Supported,
    ReadOnly(String),
    Unsupported(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DownloadProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
}

impl DownloadProgress {
    #[allow(dead_code)] // Helper shared across all three vendored desktop crates
    pub fn fraction(&self) -> Option<f32> {
        let total = self.total_bytes.filter(|&t| t > 0)?;
        Some((self.downloaded_bytes as f64 / total as f64).clamp(0.0, 1.0) as f32)
    }

    #[allow(dead_code)] // Shared UI formatting helper across vendored crates
    pub fn format_label(&self) -> String {
        let dl_mb = self.downloaded_bytes as f64 / (1024.0 * 1024.0);
        match self.total_bytes.filter(|&t| t > 0) {
            Some(total) => {
                let tot_mb = total as f64 / (1024.0 * 1024.0);
                format!("{dl_mb:.1} / {tot_mb:.1} MB")
            }
            None => format!("{dl_mb:.1} MB downloaded"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedUpdate {
    #[allow(dead_code)] // Shared staged metadata across vendored crates
    pub version: String,
    pub sha256_hex: String,
    pub zip_path: PathBuf,
    pub staging_dir: PathBuf,
    pub install_target: PathBuf,
    #[allow(dead_code)] // Exposed for Coach UI status and unit tests
    pub companions_to_swap: Vec<String>,
}

#[allow(dead_code)] // Shared UI phase contract across all three vendored desktop crates
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateDrawerPhase {
    Idle,
    Checking,
    Available,
    Downloading(DownloadProgress),
    Verifying,
    ReadyToInstall(StagedUpdate),
    Installing,
    Error(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryPolicy {
    pub max_attempts: usize,
    pub base_delay: Duration,
    pub max_delay: Duration,
    pub cleanup_settle_delay: Duration,
}

impl RetryPolicy {
    pub fn production_swap() -> Self {
        Self {
            max_attempts: 10,
            base_delay: Duration::from_millis(50),
            max_delay: Duration::from_millis(250),
            cleanup_settle_delay: Duration::ZERO,
        }
    }

    #[allow(dead_code)] // Used by production startup cleanup on non-test builds
    pub fn production_cleanup() -> Self {
        Self {
            max_attempts: 20,
            base_delay: Duration::from_millis(50),
            max_delay: Duration::from_millis(250),
            cleanup_settle_delay: Duration::from_secs(3),
        }
    }

    pub fn delay_for_attempt(&self, attempt_zero_based: usize) -> Duration {
        let factor = attempt_zero_based.saturating_add(1).min(u32::MAX as usize) as u32;
        let scaled = self.base_delay.saturating_mul(factor);
        scaled.min(self.max_delay)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnrestoredBackup {
    pub backup_path: PathBuf,
    pub target_path: PathBuf,
    #[allow(dead_code)] // Underlying OS error detail for diagnostics and tests
    pub cause: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SelfUpdateError {
    Network(String),
    Cancelled,
    ChecksumMismatch(String),
    InvalidArchive(String),
    InvalidBinary(String),
    MissingCompanionInArchive(String),
    StagedArchiveMissing(PathBuf),
    #[allow(dead_code)] // Part of shared error contract for read-only / permission failures
    PermissionDenied(String),
    SwapFailed(String),
    LaunchFailed(String),
    RollbackFailed {
        backup_path: PathBuf,
        target_path: PathBuf,
        #[allow(dead_code)] // Underlying OS error detail for diagnostics and tests
        cause: String,
        #[allow(dead_code)]
        // Additional unrestored backup/target pairs when multiple restores fail
        additional_failures: Vec<UnrestoredBackup>,
    },
}

impl SelfUpdateError {
    fn rollback_failed(mut failures: Vec<UnrestoredBackup>) -> Self {
        let first = failures.remove(0);
        Self::RollbackFailed {
            backup_path: first.backup_path,
            target_path: first.target_path,
            cause: first.cause,
            additional_failures: failures,
        }
    }

    /// True when the error can be recovered cleanly by retrying the download or install.
    pub fn is_retryable(&self) -> bool {
        !matches!(self, Self::Cancelled | Self::RollbackFailed { .. })
    }

    /// Concise, user-safe message suitable for rendering directly in the update UI.
    pub fn user_message(&self) -> String {
        match self {
            Self::Network(msg) => {
                format!("Download failed: {msg}. Try again, or reinstall from the latest release.")
            }
            Self::Cancelled => "Update download cancelled.".to_string(),
            Self::ChecksumMismatch(msg) => {
                format!(
                    "Update verification failed: {msg}. Try again, or reinstall from the latest release."
                )
            }
            Self::InvalidArchive(msg) => {
                format!(
                    "Update archive check failed: {msg}. Reinstall from the latest release if this persists."
                )
            }
            Self::InvalidBinary(msg) => {
                format!(
                    "Update binary check failed: {msg}. Reinstall from the latest release if this persists."
                )
            }
            Self::MissingCompanionInArchive(name) => format!(
                "Update archive is missing companion binary '{name}'. Existing files were not modified. Reinstall from the latest release."
            ),
            Self::StagedArchiveMissing(_) => {
                "The downloaded update file is no longer present. Click Retry to download it again."
                    .to_string()
            }
            Self::PermissionDenied(msg) => {
                format!("Permission denied: {msg}. Reinstall from the latest release.")
            }
            Self::SwapFailed(msg) => {
                format!(
                    "Could not replace the application file ({msg}). Click Retry, or reinstall from the latest release."
                )
            }
            Self::LaunchFailed(msg) => {
                format!(
                    "Could not start the updated version ({msg}). Your previous version was restored; click Retry, or reinstall from the latest release."
                )
            }
            Self::RollbackFailed {
                backup_path,
                target_path,
                additional_failures,
                ..
            } => {
                let mut pairs = vec![format!(
                    "{} back to {}",
                    backup_path.display(),
                    target_path.display()
                )];
                for extra in additional_failures {
                    pairs.push(format!(
                        "{} back to {}",
                        extra.backup_path.display(),
                        extra.target_path.display()
                    ));
                }
                format!(
                    "Update failed and automatic restore was blocked. Rename {}, or reinstall from the latest release.",
                    pairs.join("; and ")
                )
            }
        }
    }
}

impl fmt::Display for SelfUpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.user_message())
    }
}

impl std::error::Error for SelfUpdateError {}

// ---------------------------------------------------------- Injectable seams

pub trait Transport: Send + Sync {
    fn get_stream(
        &self,
        url: &str,
        timeout: Duration,
        max_bytes: u64,
        cancel: &AtomicBool,
    ) -> Result<(Box<dyn Read + Send>, Option<u64>), SelfUpdateError>;
}

pub trait FileOps: Send {
    fn exists(&self, path: &Path) -> bool;
    fn is_dir(&self, path: &Path) -> bool;
    fn is_file(&self, path: &Path) -> bool;
    fn read_dir_names(&self, dir: &Path) -> io::Result<Vec<String>>;
    fn create_dir_all(&self, path: &Path) -> io::Result<()>;
    fn probe_writable(&self, dir: &Path, probe_name: &str) -> io::Result<()>;
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove_file(&self, path: &Path) -> io::Result<()>;
    fn remove_dir_all(&self, path: &Path) -> io::Result<()>;
    fn copy_stream(&self, src: &mut dyn Read, dst: &Path) -> io::Result<u64>;
}

pub trait Extractor {
    fn extract_macos_bundle(
        &self,
        zip_path: &Path,
        stage_dir: &Path,
    ) -> Result<(), SelfUpdateError>;
}

pub trait Launcher {
    fn spawn_windows(
        &self,
        exe_path: &Path,
        args: &[String],
        cwd: Option<&Path>,
    ) -> Result<(), SelfUpdateError>;
    fn open_macos_bundle(
        &self,
        full_bundle_path: &Path,
        args: &[String],
    ) -> Result<(), SelfUpdateError>;
    /// Best-effort hook invoked strictly after a Windows in-place `.exe` swap succeeds and the
    /// updated binary has been launched, so platform callers can notify Windows Explorer
    /// (`SHChangeNotify`) to refresh cached taskbar/shortcut icons without introducing `unsafe`
    /// FFI into this `#![forbid(unsafe_code)]` module. Default is a no-op.
    fn notify_shell_icon_cache_refresh(&self) {}
}

/// Single-hop HTTP client seam so redirect-hop validation is directly unit-testable offline.
#[allow(dead_code)] // Used by UreqTransport and offline redirect-chain unit tests
pub struct HttpHopResponse {
    pub status: u16,
    pub location: Option<String>,
    pub content_length: Option<u64>,
    pub body: Box<dyn Read + Send>,
}

#[allow(dead_code)] // Seam for UreqTransport and offline redirect-chain tests
pub trait HttpHopClient: Send + Sync {
    fn get_hop(
        &self,
        url: &Url,
        user_agent: &str,
        timeout: Duration,
    ) -> Result<HttpHopResponse, SelfUpdateError>;
}

// --------------------------------------------------- URL & redirect security

fn validate_asset_url_common(raw: &str, allowed_hosts: &[&str]) -> Result<Url, SelfUpdateError> {
    if raw.is_empty() || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(SelfUpdateError::Network(
            "asset URL contains control or whitespace characters".to_string(),
        ));
    }
    let url = Url::parse(raw).map_err(|e| SelfUpdateError::Network(format!("invalid URL: {e}")))?;
    if url.scheme() != "https" {
        return Err(SelfUpdateError::Network(format!(
            "disallowed URL scheme: {}",
            url.scheme()
        )));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(SelfUpdateError::Network(
            "URL userinfo is not allowed".to_string(),
        ));
    }
    if url.port().is_some() {
        return Err(SelfUpdateError::Network(
            "non-default port is not allowed".to_string(),
        ));
    }
    let host = match url.host() {
        Some(Host::Domain(domain)) => domain.to_ascii_lowercase(),
        Some(Host::Ipv4(_) | Host::Ipv6(_)) => {
            return Err(SelfUpdateError::Network(
                "IP literal hosts are not allowed".to_string(),
            ));
        }
        None => {
            return Err(SelfUpdateError::Network("URL missing host".to_string()));
        }
    };
    if !allowed_hosts.contains(&host.as_str()) {
        return Err(SelfUpdateError::Network(format!("disallowed host: {host}")));
    }
    let raw_path = raw.split(['?', '#']).next().unwrap_or(raw);
    if raw_path.split('/').any(|seg| seg == "..") || url.path().split('/').any(|seg| seg == "..") {
        return Err(SelfUpdateError::Network(
            "URL contains path traversal".to_string(),
        ));
    }
    Ok(url)
}

/// Validates hop 0 of an asset download against the exact GitHub Release download URL contract.
pub fn validate_asset_hop0_url(
    raw: &str,
    repo_name: &str,
    version: &str,
    expected_asset_name: &str,
) -> Result<Url, SelfUpdateError> {
    let url = validate_asset_url_common(raw, &["github.com"])?;
    if url.query().is_some() || url.fragment().is_some() {
        return Err(SelfUpdateError::Network(
            "hop-0 asset URL must not contain query or fragment".to_string(),
        ));
    }
    let expected = format!(
        "https://github.com/Nemreaper/{repo_name}/releases/download/v{version}/{expected_asset_name}"
    );
    if raw != expected || url.as_str() != expected {
        return Err(SelfUpdateError::Network(
            "hop-0 asset URL does not match canonical release download path".to_string(),
        ));
    }
    Ok(url)
}

/// Validates a redirect hop (`1..=5`) URL against the asset download CDN allowlist.
/// Signed query strings are permitted on redirect hops `1..=5`.
pub fn validate_asset_redirect_url(raw: &str) -> Result<Url, SelfUpdateError> {
    validate_asset_url_common(raw, ASSET_REDIRECT_ALLOWED_HOSTS)
}

/// Pure single-hop redirect resolver enforcing hop cap (`1..=5`) and redirect host allowlist.
pub fn resolve_asset_redirect_hop(
    current: &Url,
    location: &str,
    hop_index_1_based: usize,
) -> Result<Url, SelfUpdateError> {
    if hop_index_1_based == 0 || hop_index_1_based > MAX_ASSET_REDIRECT_HOPS {
        return Err(SelfUpdateError::Network(
            "too many redirects downloading update".to_string(),
        ));
    }
    let trimmed = location.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(SelfUpdateError::Network(
            "invalid redirect Location header".to_string(),
        ));
    }
    let path_part = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    if path_part.split('/').any(|seg| seg == "..") {
        return Err(SelfUpdateError::Network(
            "redirect Location contains path traversal".to_string(),
        ));
    }
    let next = current
        .join(trimmed)
        .map_err(|e| SelfUpdateError::Network(format!("invalid redirect Location: {e}")))?;
    validate_asset_redirect_url(next.as_str())
}

/// Executes an asset GET request with manual redirect validation up to `MAX_ASSET_REDIRECT_HOPS`.
pub fn fetch_stream_with_redirects<C: HttpHopClient>(
    client: &C,
    initial_url: &str,
    user_agent: &str,
    timeout: Duration,
    max_bytes: u64,
    cancel: &AtomicBool,
) -> Result<(Box<dyn Read + Send>, Option<u64>), SelfUpdateError> {
    if cancel.load(Ordering::Acquire) {
        return Err(SelfUpdateError::Cancelled);
    }
    let mut current = validate_asset_redirect_url(initial_url)?;
    let deadline = Instant::now() + timeout;

    for hop in 0..=MAX_ASSET_REDIRECT_HOPS {
        if cancel.load(Ordering::Acquire) {
            return Err(SelfUpdateError::Cancelled);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(SelfUpdateError::Network("request timed out".to_string()));
        }
        let resp = client.get_hop(&current, user_agent, remaining)?;
        if matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
            let loc = resp.location.as_deref().ok_or_else(|| {
                SelfUpdateError::Network("redirect missing Location header".to_string())
            })?;
            current = resolve_asset_redirect_hop(&current, loc, hop + 1)?;
            continue;
        }
        if resp.status == 200 {
            if let Some(len) = resp.content_length
                && len > max_bytes
            {
                return Err(SelfUpdateError::Network(
                    "download exceeds maximum allowed size".to_string(),
                ));
            }
            return Ok((resp.body, resp.content_length));
        }
        return Err(SelfUpdateError::Network(format!(
            "unexpected HTTP status {}",
            resp.status
        )));
    }

    Err(SelfUpdateError::Network(
        "too many redirects downloading update".to_string(),
    ))
}

// --------------------------------------------- SHA256SUMS & digest checks

fn is_lower_hex_64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_ascii_hex_64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Strictly parses `SHA256SUMS.txt` against `^[0-9a-f]{64}  ([^/\\\r\n]+)$`, failing closed on
/// malformed lines, conflicting duplicate hashes, or a missing entry for `target_asset`.
pub fn parse_sha256sums(raw: &str, target_asset: &str) -> Result<String, SelfUpdateError> {
    let mut hashes: HashMap<String, String> = HashMap::new();
    let stripped = raw.strip_prefix('\u{feff}').unwrap_or(raw);

    for line in stripped.lines() {
        if line.len() < 67 {
            return Err(SelfUpdateError::ChecksumMismatch(
                "malformed line in SHA256SUMS.txt".to_string(),
            ));
        }
        let Some((hash, rest)) = line.split_at_checked(64) else {
            return Err(SelfUpdateError::ChecksumMismatch(
                "malformed line in SHA256SUMS.txt".to_string(),
            ));
        };
        if !is_lower_hex_64(hash) {
            return Err(SelfUpdateError::ChecksumMismatch(
                "invalid SHA-256 hash format in SHA256SUMS.txt".to_string(),
            ));
        }
        let Some(filename) = rest.strip_prefix("  ") else {
            return Err(SelfUpdateError::ChecksumMismatch(
                "invalid delimiter in SHA256SUMS.txt".to_string(),
            ));
        };
        if filename.is_empty()
            || filename.starts_with(' ')
            || filename.ends_with(' ')
            || filename == "."
            || filename == ".."
            || filename
                .bytes()
                .any(|b| matches!(b, b'/' | b'\\' | b'\r' | b'\n' | b'\0'))
        {
            return Err(SelfUpdateError::ChecksumMismatch(
                "invalid filename in SHA256SUMS.txt".to_string(),
            ));
        }
        if let Some(prev) = hashes.get(filename) {
            if prev != hash {
                return Err(SelfUpdateError::ChecksumMismatch(format!(
                    "conflicting duplicate SHA-256 entries for {filename}"
                )));
            }
        } else {
            hashes.insert(filename.to_string(), hash.to_string());
        }
    }

    hashes.remove(target_asset).ok_or_else(|| {
        SelfUpdateError::ChecksumMismatch(format!(
            "SHA256SUMS.txt does not contain an entry for {target_asset}"
        ))
    })
}

/// Cross-checks optional GitHub API `assets[].digest` (`"sha256:<64-hex>"`) against `SHA256SUMS.txt`.
pub fn verify_api_digest_matches(
    expected_sha256: &str,
    api_digest: Option<&str>,
) -> Result<(), SelfUpdateError> {
    let Some(raw) = api_digest else {
        return Ok(());
    };
    let Some(hex) = raw.strip_prefix("sha256:") else {
        return Err(SelfUpdateError::ChecksumMismatch(
            "unexpected GitHub asset digest format".to_string(),
        ));
    };
    if !is_ascii_hex_64(hex) {
        return Err(SelfUpdateError::ChecksumMismatch(
            "malformed GitHub asset digest".to_string(),
        ));
    }
    if !hex.eq_ignore_ascii_case(expected_sha256) {
        return Err(SelfUpdateError::ChecksumMismatch(
            "GitHub asset digest conflicts with SHA256SUMS.txt".to_string(),
        ));
    }
    Ok(())
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Re-hashes a file on disk using SHA-256, returning `StagedArchiveMissing` if removed.
pub fn hash_file_sha256(path: &Path) -> Result<String, SelfUpdateError> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(SelfUpdateError::StagedArchiveMissing(path.to_path_buf()));
        }
        Err(e) => {
            return Err(SelfUpdateError::InvalidArchive(format!(
                "failed to open staged archive: {e}"
            )));
        }
    };
    let mut hasher = Sha256::new();
    let mut buf = [0u8; STREAM_CHUNK_BYTES];
    loop {
        let n = file.read(&mut buf).map_err(|e| {
            SelfUpdateError::InvalidArchive(format!("failed to read staged archive: {e}"))
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(encode_hex_lower(&hasher.finalize()))
}

// ------------------------------------ ZIP safety & executable magic checks

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZipValidationSummary {
    pub entry_names: Vec<String>,
    #[allow(dead_code)] // Exposed for diagnostics and decompression-cap tests
    pub total_actual_bytes: u64,
}

fn has_windows_drive_prefix(path_str: &str) -> bool {
    let b = path_str.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

fn validate_symlink_target_within_root(
    entry_name: &str,
    target: &str,
) -> Result<(), SelfUpdateError> {
    if target.is_empty()
        || target.starts_with('/')
        || target.contains('\\')
        || target.contains('\0')
        || has_windows_drive_prefix(target)
    {
        return Err(SelfUpdateError::InvalidArchive(format!(
            "archive symlink '{entry_name}' points outside archive root"
        )));
    }
    let mut depth: Vec<&str> = entry_name.split('/').filter(|s| !s.is_empty()).collect();
    // Pop the symlink entry itself to obtain its parent directory inside the archive root.
    let _ = depth.pop();

    for seg in target.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if depth.pop().is_none() {
                    return Err(SelfUpdateError::InvalidArchive(format!(
                        "archive symlink '{entry_name}' escapes archive root"
                    )));
                }
            }
            other => depth.push(other),
        }
    }
    Ok(())
}

/// Validates a ZIP archive in pure Rust before extraction or swap:
/// rejects path traversal, absolute paths, drive prefixes, backslashes, escaping symlinks,
/// >512 entries, and >128 MiB of ACTUAL decompressed bytes read (catching spoofed ZIP headers).
pub fn validate_zip_archive(zip_path: &Path) -> Result<ZipValidationSummary, SelfUpdateError> {
    validate_zip_archive_with_limit(zip_path, MAX_DECOMPRESSED_BYTES)
}

fn validate_zip_archive_with_limit(
    zip_path: &Path,
    max_decompressed_bytes: u64,
) -> Result<ZipValidationSummary, SelfUpdateError> {
    let file = match File::open(zip_path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(SelfUpdateError::StagedArchiveMissing(
                zip_path.to_path_buf(),
            ));
        }
        Err(e) => {
            return Err(SelfUpdateError::InvalidArchive(format!(
                "unable to open archive: {e}"
            )));
        }
    };
    let mut archive = ZipArchive::new(file)
        .map_err(|e| SelfUpdateError::InvalidArchive(format!("corrupt ZIP archive: {e}")))?;

    if archive.len() > MAX_ZIP_ENTRIES {
        return Err(SelfUpdateError::InvalidArchive(format!(
            "archive has {} entries (limit {MAX_ZIP_ENTRIES})",
            archive.len()
        )));
    }

    let mut entry_names = Vec::with_capacity(archive.len());
    let mut total_actual_bytes: u64 = 0;
    let mut buf = [0u8; STREAM_CHUNK_BYTES];

    for idx in 0..archive.len() {
        let mut entry = archive.by_index(idx).map_err(|e| {
            SelfUpdateError::InvalidArchive(format!("unable to read ZIP entry #{idx}: {e}"))
        })?;
        let name = entry
            .name()
            .map_err(|e| SelfUpdateError::InvalidArchive(format!("invalid ZIP entry name: {e}")))?
            .into_owned();
        if name.is_empty()
            || name.starts_with('/')
            || name.contains('\\')
            || name.contains('\0')
            || has_windows_drive_prefix(&name)
            || name.split('/').any(|seg| seg == "..")
            || entry.enclosed_name().is_none()
        {
            return Err(SelfUpdateError::InvalidArchive(format!(
                "disallowed ZIP entry path: {name:?}"
            )));
        }

        let is_symlink = entry.is_symlink();
        let remaining = max_decompressed_bytes.saturating_sub(total_actual_bytes);
        let entry_cap = if is_symlink {
            remaining.min(MAX_SYMLINK_TARGET_BYTES)
        } else {
            remaining
        };

        let mut symlink_bytes = Vec::new();
        let mut bounded = (&mut entry).take(entry_cap.saturating_add(1));
        loop {
            let n = bounded.read(&mut buf).map_err(|e| {
                SelfUpdateError::InvalidArchive(format!("failed decompressing '{name}': {e}"))
            })?;
            if n == 0 {
                break;
            }
            total_actual_bytes = total_actual_bytes.saturating_add(n as u64);
            if total_actual_bytes > max_decompressed_bytes {
                return Err(SelfUpdateError::InvalidArchive(
                    "archive exceeds 128 MiB decompressed size limit".to_string(),
                ));
            }
            if is_symlink {
                symlink_bytes.extend_from_slice(&buf[..n]);
                if symlink_bytes.len() as u64 > MAX_SYMLINK_TARGET_BYTES {
                    return Err(SelfUpdateError::InvalidArchive(format!(
                        "archive symlink target '{name}' exceeds size limit"
                    )));
                }
            }
        }

        if is_symlink {
            let target = std::str::from_utf8(&symlink_bytes).map_err(|_| {
                SelfUpdateError::InvalidArchive(format!(
                    "archive symlink '{name}' has non-UTF-8 target"
                ))
            })?;
            validate_symlink_target_within_root(&name, target)?;
        }

        entry_names.push(name);
    }

    Ok(ZipValidationSummary {
        entry_names,
        total_actual_bytes,
    })
}

/// Validates Windows PE executable headers (`MZ` + valid in-bounds `e_lfanew` -> `PE\0\0`).
pub fn validate_pe_file(path: &Path) -> Result<(), SelfUpdateError> {
    let mut file = File::open(path)
        .map_err(|e| SelfUpdateError::InvalidBinary(format!("unable to open PE binary: {e}")))?;
    let file_len = file
        .metadata()
        .map_err(|e| SelfUpdateError::InvalidBinary(format!("unable to stat PE binary: {e}")))?
        .len();
    if file_len < 64 {
        return Err(SelfUpdateError::InvalidBinary(
            "file is too small to be a valid Windows PE executable".to_string(),
        ));
    }
    let mut dos_hdr = [0u8; 64];
    file.read_exact(&mut dos_hdr)
        .map_err(|e| SelfUpdateError::InvalidBinary(format!("unable to read DOS header: {e}")))?;
    if &dos_hdr[0..2] != b"MZ" {
        return Err(SelfUpdateError::InvalidBinary(
            "missing Windows PE MZ signature".to_string(),
        ));
    }
    let e_lfanew =
        u32::from_le_bytes([dos_hdr[0x3c], dos_hdr[0x3d], dos_hdr[0x3e], dos_hdr[0x3f]]) as u64;
    if e_lfanew < 64 || e_lfanew.checked_add(4).is_none_or(|end| end > file_len) {
        return Err(SelfUpdateError::InvalidBinary(
            "invalid Windows PE header offset".to_string(),
        ));
    }
    file.seek(SeekFrom::Start(e_lfanew))
        .map_err(|e| SelfUpdateError::InvalidBinary(format!("unable to seek to PE header: {e}")))?;
    let mut pe_sig = [0u8; 4];
    file.read_exact(&mut pe_sig)
        .map_err(|e| SelfUpdateError::InvalidBinary(format!("unable to read PE signature: {e}")))?;
    if &pe_sig != b"PE\0\0" {
        return Err(SelfUpdateError::InvalidBinary(
            "missing Windows PE signature".to_string(),
        ));
    }
    Ok(())
}

/// Validates a 4-byte Mach-O / Universal Fat binary magic header.
pub fn is_valid_macho_magic(magic: [u8; 4]) -> bool {
    matches!(
        u32::from_be_bytes(magic),
        0xCAFE_BABE | 0xBEBA_FECA | 0xFEED_FACF | 0xCFFA_EDFE | 0xFEED_FACE | 0xCEFA_EDFE
    )
}

/// Validates a macOS Mach-O / Universal binary on disk.
pub fn validate_macho_file(path: &Path) -> Result<(), SelfUpdateError> {
    let mut file = File::open(path).map_err(|e| {
        SelfUpdateError::InvalidBinary(format!("unable to open Mach-O binary: {e}"))
    })?;
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic).map_err(|_| {
        SelfUpdateError::InvalidBinary("file is too small to be a Mach-O binary".to_string())
    })?;
    if !is_valid_macho_magic(magic) {
        return Err(SelfUpdateError::InvalidBinary(
            "invalid macOS Mach-O magic header".to_string(),
        ));
    }
    Ok(())
}

// --------------------------------------- Capability pre-flight & macOS path

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedMacOsBundle {
    pub bundle_parent: PathBuf,
    pub bundle_path: PathBuf,
    pub actual_bundle_name: String,
}

/// Resolves `.../<actual_bundle_name>/Contents/MacOS/<actual_exe_name>` and rejects
/// `/AppTranslocation/` or non-bundle runs.
pub fn resolve_macos_bundle(exe_path: &Path) -> Result<ResolvedMacOsBundle, String> {
    let path_lossy = exe_path.to_string_lossy();
    let normalized = path_lossy.replace('\\', "/");
    if normalized.contains("/AppTranslocation/") {
        return Err(
            "App is running from macOS App Translocation. Move it to Applications and reopen it, or reinstall from the latest release."
                .to_string(),
        );
    }

    let macos_dir = exe_path
        .parent()
        .filter(|p| p.file_name().and_then(|n| n.to_str()) == Some("MacOS"))
        .ok_or_else(|| {
            "App is running outside a macOS .app bundle. Reinstall from the latest release."
                .to_string()
        })?;
    let contents_dir = macos_dir
        .parent()
        .filter(|p| p.file_name().and_then(|n| n.to_str()) == Some("Contents"))
        .ok_or_else(|| {
            "App is running outside a macOS .app bundle. Reinstall from the latest release."
                .to_string()
        })?;
    let bundle_path = contents_dir.parent().ok_or_else(|| {
        "App is running outside a macOS .app bundle. Reinstall from the latest release.".to_string()
    })?;
    let actual_bundle_name = bundle_path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| n.ends_with(".app") && n.len() > 4)
        .ok_or_else(|| {
            "App is running outside a macOS .app bundle. Reinstall from the latest release."
                .to_string()
        })?
        .to_string();
    let bundle_parent = bundle_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            "Cannot determine parent folder for macOS .app bundle. Reinstall from the latest release."
                .to_string()
        })?
        .to_path_buf();

    Ok(ResolvedMacOsBundle {
        bundle_parent,
        bundle_path: bundle_path.to_path_buf(),
        actual_bundle_name,
    })
}

/// Parameterized capability pre-flight check (supports cross-platform offline testing).
pub fn check_install_capability_for(
    platform: TargetPlatform,
    exe_path: &Path,
    pid: u32,
    files: &dyn FileOps,
) -> InstallCapability {
    let probe_name = format!("{WRITE_PROBE_PREFIX}{pid}");
    match platform {
        TargetPlatform::Windows => {
            let Some(exe_dir) = exe_path.parent().filter(|p| !p.as_os_str().is_empty()) else {
                return InstallCapability::Unsupported(
                    "Unable to determine application install folder. Reinstall from the latest release."
                        .to_string(),
                );
            };
            if exe_path.file_name().and_then(|n| n.to_str()).is_none() {
                return InstallCapability::Unsupported(
                    "Unable to determine executable filename. Reinstall from the latest release."
                        .to_string(),
                );
            }
            match files.probe_writable(exe_dir, &probe_name) {
                Ok(()) => InstallCapability::Supported,
                Err(_) => InstallCapability::ReadOnly(
                    "Install folder is read-only. Move the app to a writable folder or reinstall from the latest release."
                        .to_string(),
                ),
            }
        }
        TargetPlatform::MacOs => match resolve_macos_bundle(exe_path) {
            Ok(bundle) => match files.probe_writable(&bundle.bundle_parent, &probe_name) {
                Ok(()) => InstallCapability::Supported,
                Err(_) => InstallCapability::ReadOnly(
                    "Applications folder is not writable. Move the app to a writable folder or reinstall from the latest release."
                        .to_string(),
                ),
            },
            Err(reason) => InstallCapability::Unsupported(reason),
        },
        TargetPlatform::Other => InstallCapability::Unsupported(
            "In-app updates are not available on this platform. Reinstall from the latest release."
                .to_string(),
        ),
    }
}

/// Checks install capability for the currently running binary on the active OS.
pub fn check_install_capability(files: &dyn FileOps) -> InstallCapability {
    let Ok(exe_path) = std::env::current_exe() else {
        return InstallCapability::Unsupported(
            "Unable to locate current executable. Reinstall from the latest release.".to_string(),
        );
    };
    check_install_capability_for(
        TargetPlatform::current(),
        &exe_path,
        std::process::id(),
        files,
    )
}

/// Absolutizes a relative CLI directory argument (e.g., `--data-dir` or `--root`) for relaunch.
#[allow(dead_code)] // Used by Coach crates that preserve --data-dir / --root across relaunch
pub fn absolutize_cli_path(raw: &Path) -> PathBuf {
    if raw.is_absolute() {
        raw.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(raw)
    } else {
        raw.to_path_buf()
    }
}

// ----------------------------------------- Streaming download & staging

fn is_retryable_read_timeout(err: &io::Error) -> bool {
    if matches!(
        err.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    ) {
        return true;
    }
    matches!(
        err.get_ref().and_then(|e| e.downcast_ref::<ureq::Error>()),
        Some(ureq::Error::Timeout(ureq::Timeout::PerRead))
    )
}

fn read_stream_to_vec(
    reader: &mut dyn Read,
    max_bytes: u64,
    overall_timeout: Duration,
    stall_timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Vec<u8>, SelfUpdateError> {
    let mut out = Vec::new();
    let mut buf = [0u8; STREAM_CHUNK_BYTES];
    let overall_deadline = Instant::now() + overall_timeout;
    let mut last_progress = Instant::now();

    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(SelfUpdateError::Cancelled);
        }
        if Instant::now() >= overall_deadline {
            return Err(SelfUpdateError::Network("download timed out".to_string()));
        }
        if last_progress.elapsed() >= stall_timeout {
            return Err(SelfUpdateError::Network(
                "download stalled without progress".to_string(),
            ));
        }

        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                last_progress = Instant::now();
                n
            }
            Err(err) if is_retryable_read_timeout(&err) => continue,
            Err(err) => {
                return Err(SelfUpdateError::Network(err.to_string()));
            }
        };

        let next_len = (out.len() as u64).saturating_add(n as u64);
        if next_len > max_bytes {
            return Err(SelfUpdateError::Network(
                "response exceeds size cap".to_string(),
            ));
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn stream_archive_to_part_and_hash<F>(
    reader: &mut dyn Read,
    part_path: &Path,
    total_bytes: Option<u64>,
    max_bytes: u64,
    overall_timeout: Duration,
    stall_timeout: Duration,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<String, SelfUpdateError>
where
    F: FnMut(DownloadProgress),
{
    let mut out = File::create(part_path)
        .map_err(|e| SelfUpdateError::Network(format!("failed to create staging file: {e}")))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; STREAM_CHUNK_BYTES];
    let mut downloaded: u64 = 0;
    let overall_deadline = Instant::now() + overall_timeout;
    let mut last_progress = Instant::now();
    let mut last_emit = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now);

    on_progress(DownloadProgress {
        downloaded_bytes: 0,
        total_bytes,
    });

    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(SelfUpdateError::Cancelled);
        }
        if Instant::now() >= overall_deadline {
            return Err(SelfUpdateError::Network("download timed out".to_string()));
        }
        if last_progress.elapsed() >= stall_timeout {
            return Err(SelfUpdateError::Network(
                "download stalled without progress".to_string(),
            ));
        }

        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                last_progress = Instant::now();
                n
            }
            Err(err) if is_retryable_read_timeout(&err) => continue,
            Err(err) => {
                return Err(SelfUpdateError::Network(err.to_string()));
            }
        };

        downloaded = downloaded.saturating_add(n as u64);
        if downloaded > max_bytes {
            return Err(SelfUpdateError::Network(
                "archive exceeds 64 MiB download size cap".to_string(),
            ));
        }
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n])
            .map_err(|e| SelfUpdateError::Network(format!("failed writing staging file: {e}")))?;

        if last_emit.elapsed() >= Duration::from_millis(50) {
            last_emit = Instant::now();
            on_progress(DownloadProgress {
                downloaded_bytes: downloaded,
                total_bytes,
            });
        }
    }

    out.flush()
        .map_err(|e| SelfUpdateError::Network(format!("failed flushing staging file: {e}")))?;
    on_progress(DownloadProgress {
        downloaded_bytes: downloaded,
        total_bytes,
    });
    Ok(encode_hex_lower(&hasher.finalize()))
}

/// Downloads `SHA256SUMS.txt` and the matching platform ZIP into a per-PID staging folder,
/// verifies SHA-256 + optional GitHub API digest, and pre-validates ZIP safety before returning.
#[allow(clippy::too_many_arguments)]
pub fn download_and_stage_with<F, V>(
    config: &SelfUpdateConfig,
    platform: TargetPlatform,
    version: &str,
    assets: &[ReleaseAsset],
    current_exe: &Path,
    pid: u32,
    transport: &dyn Transport,
    files: &dyn FileOps,
    cancel: &AtomicBool,
    on_progress: F,
    mut on_verifying: V,
) -> Result<StagedUpdate, SelfUpdateError>
where
    F: FnMut(DownloadProgress),
    V: FnMut(),
{
    let expected_asset_name = config
        .expected_asset_name(platform, version)
        .ok_or_else(|| {
            SelfUpdateError::Network(
                "in-app download is not supported on this platform".to_string(),
            )
        })?;

    let install_target = match platform {
        TargetPlatform::Windows => {
            if current_exe.parent().is_none() || current_exe.file_name().is_none() {
                return Err(SelfUpdateError::SwapFailed(
                    "invalid running executable path".to_string(),
                ));
            }
            current_exe.to_path_buf()
        }
        TargetPlatform::MacOs => {
            resolve_macos_bundle(current_exe)
                .map_err(SelfUpdateError::SwapFailed)?
                .bundle_path
        }
        TargetPlatform::Other => {
            return Err(SelfUpdateError::Network(
                "in-app download is not supported on this platform".to_string(),
            ));
        }
    };

    let matching_asset = assets.iter().find(|a| a.name == expected_asset_name);
    if let Some(asset) = matching_asset {
        let _ = validate_asset_hop0_url(
            &asset.browser_download_url,
            config.repo_name,
            version,
            &expected_asset_name,
        )?;
    }

    let sums_url = config.hop0_asset_url(version, "SHA256SUMS.txt");
    let _ = validate_asset_hop0_url(&sums_url, config.repo_name, version, "SHA256SUMS.txt")?;
    let zip_url = config.hop0_asset_url(version, &expected_asset_name);
    let _ = validate_asset_hop0_url(&zip_url, config.repo_name, version, &expected_asset_name)?;

    let staging_dir = config
        .data_dir
        .join(UPDATE_STAGING_DIR_NAME)
        .join(format!("pid-{pid}-v{version}"));
    if files.exists(&staging_dir) {
        let _ = files.remove_dir_all(&staging_dir);
    }
    files
        .create_dir_all(&staging_dir)
        .map_err(|e| SelfUpdateError::Network(format!("failed to create staging folder: {e}")))?;

    let result = (|| -> Result<StagedUpdate, SelfUpdateError> {
        // 1. Fetch and strictly parse SHA256SUMS.txt.
        let (mut sums_reader, _) =
            transport.get_stream(&sums_url, SHA256SUMS_TIMEOUT, MAX_SHA256SUMS_BYTES, cancel)?;
        let sums_bytes = read_stream_to_vec(
            &mut *sums_reader,
            MAX_SHA256SUMS_BYTES,
            SHA256SUMS_TIMEOUT,
            ARCHIVE_STALL_TIMEOUT,
            cancel,
        )?;
        let sums_text = std::str::from_utf8(&sums_bytes).map_err(|_| {
            SelfUpdateError::ChecksumMismatch("SHA256SUMS.txt is not valid UTF-8".to_string())
        })?;
        let expected_sha256 = parse_sha256sums(sums_text, &expected_asset_name)?;

        // 2. Cross-check optional GitHub API asset digest before downloading.
        let api_digest = matching_asset.and_then(|a| a.digest.as_deref());
        verify_api_digest_matches(&expected_sha256, api_digest)?;

        // 3. Stream platform ZIP to .part while hashing.
        let (mut zip_reader, content_length) = transport.get_stream(
            &zip_url,
            ARCHIVE_DOWNLOAD_TIMEOUT,
            MAX_ARCHIVE_BYTES,
            cancel,
        )?;
        if let Some(len) = content_length
            && len > MAX_ARCHIVE_BYTES
        {
            return Err(SelfUpdateError::Network(
                "archive exceeds 64 MiB download size cap".to_string(),
            ));
        }
        let total_hint =
            content_length.or_else(|| matching_asset.map(|a| a.size).filter(|&s| s > 0));
        let part_path = staging_dir.join(format!("{expected_asset_name}.part"));
        let actual_sha256 = stream_archive_to_part_and_hash(
            &mut *zip_reader,
            &part_path,
            total_hint,
            MAX_ARCHIVE_BYTES,
            ARCHIVE_DOWNLOAD_TIMEOUT,
            ARCHIVE_STALL_TIMEOUT,
            cancel,
            on_progress,
        )?;

        // 4. Verify SHA-256 BEFORE opening the archive.
        on_verifying();
        if actual_sha256 != expected_sha256 {
            return Err(SelfUpdateError::ChecksumMismatch(
                "downloaded archive SHA-256 does not match SHA256SUMS.txt".to_string(),
            ));
        }

        let zip_path = staging_dir.join(&expected_asset_name);
        retry_io(RetryPolicy::production_swap(), || {
            files.rename(&part_path, &zip_path)
        })
        .map_err(|e| SelfUpdateError::Network(format!("failed to finalize staging file: {e}")))?;

        // 5. Pre-validate ZIP safety on both Windows and macOS.
        let summary = validate_zip_archive(&zip_path)?;

        // 6. Verify expected archive members and Windows companions.
        let mut companions_to_swap = Vec::new();
        match platform {
            TargetPlatform::Windows => {
                if !summary
                    .entry_names
                    .iter()
                    .any(|n| n == config.windows_primary_exe)
                {
                    return Err(SelfUpdateError::InvalidArchive(format!(
                        "archive is missing '{}'",
                        config.windows_primary_exe
                    )));
                }
                let exe_dir = current_exe.parent().ok_or_else(|| {
                    SelfUpdateError::SwapFailed("missing executable parent folder".to_string())
                })?;
                for &comp in config.windows_companion_exes {
                    if files.exists(&exe_dir.join(comp)) {
                        if !summary.entry_names.iter().any(|n| n == comp) {
                            return Err(SelfUpdateError::MissingCompanionInArchive(
                                comp.to_string(),
                            ));
                        }
                        companions_to_swap.push(comp.to_string());
                    }
                }
            }
            TargetPlatform::MacOs => {
                let expected_bundle_exe = format!(
                    "{}/Contents/MacOS/{}",
                    config.macos_app_bundle, config.macos_primary_exe
                );
                if !summary
                    .entry_names
                    .iter()
                    .any(|n| n == &expected_bundle_exe)
                {
                    return Err(SelfUpdateError::InvalidArchive(format!(
                        "archive is missing '{expected_bundle_exe}'"
                    )));
                }
            }
            TargetPlatform::Other => unreachable!(),
        }

        Ok(StagedUpdate {
            version: version.to_string(),
            sha256_hex: expected_sha256,
            zip_path,
            staging_dir: staging_dir.clone(),
            install_target,
            companions_to_swap,
        })
    })();

    if result.is_err() {
        let _ = files.remove_dir_all(&staging_dir);
    }
    result
}

// ----------------------------------------- Retry backoff & swap + rollback

fn is_retryable_fs_error(err: &io::Error) -> bool {
    if matches!(
        err.kind(),
        io::ErrorKind::PermissionDenied
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::Interrupted
            | io::ErrorKind::ResourceBusy
    ) {
        return true;
    }
    matches!(err.raw_os_error(), Some(5 | 32 | 33))
}

fn retry_io<T, F>(policy: RetryPolicy, mut op: F) -> io::Result<T>
where
    F: FnMut() -> io::Result<T>,
{
    let max_attempts = policy.max_attempts.max(1);
    let mut attempt = 0usize;
    loop {
        match op() {
            Ok(v) => return Ok(v),
            Err(err) if attempt + 1 < max_attempts && is_retryable_fs_error(&err) => {
                let delay = policy.delay_for_attempt(attempt);
                if !delay.is_zero() {
                    std::thread::sleep(delay);
                }
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

fn find_owned_backups(files: &dyn FileOps, dir: &Path, base_name: &str) -> Vec<PathBuf> {
    let default_name = format!("{base_name}.old");
    let pid_prefix = format!("{base_name}.old.");
    let mut found = Vec::new();
    if let Ok(mut names) = files.read_dir_names(dir) {
        names.sort();
        if names.iter().any(|n| n == &default_name) {
            found.push(dir.join(&default_name));
        }
        for name in names {
            if name.strip_prefix(&pid_prefix).is_some_and(is_ascii_digits) {
                found.push(dir.join(name));
            }
        }
    } else {
        let default_path = dir.join(&default_name);
        if files.exists(&default_path) {
            found.push(default_path);
        }
    }
    found
}

fn rollback_windows_swap(
    files: &dyn FileOps,
    retry: RetryPolicy,
    placed: &[PathBuf],
    backed_up: &[(PathBuf, PathBuf)],
    new_paths: &[PathBuf],
    pid: u32,
) -> Result<(), SelfUpdateError> {
    // 1. Remove or move aside newly placed executables so original paths are free (primary first).
    for (idx, placed_path) in placed.iter().enumerate() {
        if files.exists(placed_path)
            && retry_io(retry, || files.remove_file(placed_path)).is_err()
            && let (Some(parent), Some(name)) = (
                placed_path.parent(),
                placed_path.file_name().and_then(|n| n.to_str()),
            )
        {
            let aside = parent.join(format!("{name}.new.{pid}{idx}"));
            let _ = retry_io(retry, || files.rename(placed_path, &aside));
        }
    }

    // 2. Attempt EVERY restore (primary first, then every companion), collecting all failures.
    let mut failures: Vec<UnrestoredBackup> = Vec::new();
    for (orig_path, backup_path) in backed_up {
        if let Err(err) = retry_io(retry, || files.rename(backup_path, orig_path)) {
            failures.push(UnrestoredBackup {
                backup_path: backup_path.clone(),
                target_path: orig_path.clone(),
                cause: err.to_string(),
            });
        }
    }

    // 3. Clean up any leftover .new.<pid> files.
    for np in new_paths {
        if files.exists(np) {
            let _ = retry_io(retry, || files.remove_file(np));
        }
    }

    if !failures.is_empty() {
        return Err(SelfUpdateError::rollback_failed(failures));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_windows_swap(
    config: &SelfUpdateConfig,
    staged: &StagedUpdate,
    pid: u32,
    cwd: Option<&Path>,
    retry: RetryPolicy,
    files: &dyn FileOps,
    launcher: &dyn Launcher,
) -> Result<(), SelfUpdateError> {
    let exe_dir = staged
        .install_target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            SelfUpdateError::SwapFailed("missing install directory for target binary".to_string())
        })?;
    let actual_primary_name = staged
        .install_target
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| SelfUpdateError::SwapFailed("invalid target executable name".to_string()))?
        .to_string();

    // Pre-swap recovery guard (F2): if a live target is missing while an owned .old backup exists,
    // NEVER delete the backup; restore it first or return RollbackFailed with all unrestored pairs.
    let mut missing_restore_failures: Vec<UnrestoredBackup> = Vec::new();
    for disk_name in std::iter::once(actual_primary_name.as_str())
        .chain(config.windows_companion_exes.iter().copied())
    {
        let orig_path = exe_dir.join(disk_name);
        if !files.exists(&orig_path) {
            let backups = find_owned_backups(files, exe_dir, disk_name);
            if let Some(first_backup) = backups.first() {
                let mut restored = false;
                let mut last_err = String::new();
                for backup in &backups {
                    match retry_io(retry, || files.rename(backup, &orig_path)) {
                        Ok(()) => {
                            restored = true;
                            break;
                        }
                        Err(err) => {
                            last_err = err.to_string();
                        }
                    }
                }
                if !restored {
                    missing_restore_failures.push(UnrestoredBackup {
                        backup_path: first_backup.clone(),
                        target_path: orig_path,
                        cause: last_err,
                    });
                }
            }
        }
    }
    if !missing_restore_failures.is_empty() {
        return Err(SelfUpdateError::rollback_failed(missing_restore_failures));
    }
    if !files.exists(&staged.install_target) {
        return Err(SelfUpdateError::SwapFailed(format!(
            "existing executable '{actual_primary_name}' is missing from disk"
        )));
    }

    // Determine exact swap plan: (zip_member_name, on_disk_target_name).
    let mut swap_items: Vec<(&str, String)> =
        vec![(config.windows_primary_exe, actual_primary_name)];
    for &comp in config.windows_companion_exes {
        if files.exists(&exe_dir.join(comp)) {
            swap_items.push((comp, comp.to_string()));
        }
    }

    // Open re-hashed ZIP and verify all required entries exist BEFORE mutating anything on disk.
    let zip_file = File::open(&staged.zip_path).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            SelfUpdateError::StagedArchiveMissing(staged.zip_path.clone())
        } else {
            SelfUpdateError::InvalidArchive(format!("failed to reopen staged archive: {e}"))
        }
    })?;
    let mut archive = ZipArchive::new(zip_file).map_err(|e| {
        SelfUpdateError::InvalidArchive(format!("failed to read staged archive: {e}"))
    })?;

    for (idx, (member_name, _)) in swap_items.iter().enumerate() {
        if archive.index_for_name(member_name).is_none() {
            if idx == 0 {
                return Err(SelfUpdateError::InvalidArchive(format!(
                    "archive is missing primary executable '{member_name}'"
                )));
            }
            return Err(SelfUpdateError::MissingCompanionInArchive(
                (*member_name).to_string(),
            ));
        }
    }

    // Extract primary (and required companions) to same-volume <name>.new.<pid> and validate PE magic.
    let mut new_paths: Vec<PathBuf> = Vec::with_capacity(swap_items.len());
    for (member_name, disk_name) in &swap_items {
        let new_path = exe_dir.join(format!("{disk_name}.new.{pid}"));
        let extract_res = (|| -> Result<(), SelfUpdateError> {
            let entry = archive.by_name(member_name).map_err(|e| {
                SelfUpdateError::InvalidArchive(format!("missing '{member_name}' in archive: {e}"))
            })?;
            let mut bounded = entry.take(MAX_DECOMPRESSED_BYTES.saturating_add(1));
            let written = files.copy_stream(&mut bounded, &new_path).map_err(|e| {
                SelfUpdateError::SwapFailed(format!("failed extracting {disk_name}: {e}"))
            })?;
            if written > MAX_DECOMPRESSED_BYTES {
                return Err(SelfUpdateError::InvalidArchive(
                    "extracted binary exceeds 128 MiB limit".to_string(),
                ));
            }
            validate_pe_file(&new_path)?;
            Ok(())
        })();

        new_paths.push(new_path);
        if let Err(err) = extract_res {
            for np in &new_paths {
                if files.exists(np) {
                    let _ = retry_io(retry, || files.remove_file(np));
                }
            }
            return Err(err);
        }
    }
    drop(archive);

    // Phase 1: Move running binaries to <name>.old (or <name>.old.<pid> if stale .old is locked).
    let mut backed_up: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(swap_items.len());
    for (_, disk_name) in &swap_items {
        let orig_path = exe_dir.join(disk_name);
        let default_old = exe_dir.join(format!("{disk_name}.old"));
        if !files.exists(&orig_path) {
            rollback_windows_swap(files, retry, &[], &backed_up, &new_paths, pid)?;
            if files.exists(&default_old) {
                return Err(SelfUpdateError::rollback_failed(vec![UnrestoredBackup {
                    backup_path: default_old,
                    target_path: orig_path,
                    cause: "live executable missing before backup".to_string(),
                }]));
            }
            return Err(SelfUpdateError::SwapFailed(format!(
                "existing executable '{disk_name}' is missing from disk"
            )));
        }
        let backup_path = if files.exists(&default_old) {
            if retry_io(retry, || files.remove_file(&default_old)).is_ok() {
                default_old
            } else {
                exe_dir.join(format!("{disk_name}.old.{pid}"))
            }
        } else {
            default_old
        };

        if let Err(err) = retry_io(retry, || files.rename(&orig_path, &backup_path)) {
            rollback_windows_swap(files, retry, &[], &backed_up, &new_paths, pid)?;
            return Err(SelfUpdateError::SwapFailed(format!(
                "failed backing up {disk_name}: {err}"
            )));
        }
        backed_up.push((orig_path, backup_path));
    }

    // Phase 2: Move <name>.new.<pid> -> <name> with retry backoff.
    let mut placed: Vec<PathBuf> = Vec::with_capacity(swap_items.len());
    for (idx, (_, disk_name)) in swap_items.iter().enumerate() {
        let new_path = &new_paths[idx];
        let orig_path = exe_dir.join(disk_name);
        if let Err(err) = retry_io(retry, || files.rename(new_path, &orig_path)) {
            rollback_windows_swap(files, retry, &placed, &backed_up, &new_paths, pid)?;
            return Err(SelfUpdateError::SwapFailed(format!(
                "failed placing updated {disk_name}: {err}"
            )));
        }
        placed.push(orig_path);
    }

    // Phase 3: Relaunch updated primary executable; roll back all swapped binaries if spawn fails.
    if let Err(launch_err) =
        launcher.spawn_windows(&staged.install_target, &config.relaunch_args, cwd)
    {
        rollback_windows_swap(files, retry, &placed, &backed_up, &new_paths, pid)?;
        return Err(launch_err);
    }

    // Phase 4: Best-effort shell icon-cache refresh strictly after the new executable is in place
    // on disk and confirmed launched (never on swap or launch rollback).
    launcher.notify_shell_icon_cache_refresh();

    let _ = files.remove_dir_all(&staged.staging_dir);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_macos_swap(
    config: &SelfUpdateConfig,
    staged: &StagedUpdate,
    pid: u32,
    retry: RetryPolicy,
    files: &dyn FileOps,
    extractor: &dyn Extractor,
    launcher: &dyn Launcher,
) -> Result<(), SelfUpdateError> {
    let bundle_path = &staged.install_target;
    let bundle_parent = bundle_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            SelfUpdateError::SwapFailed("missing parent folder for .app bundle".to_string())
        })?;
    let actual_bundle_name = bundle_path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| n.ends_with(".app") && n.len() > 4)
        .ok_or_else(|| SelfUpdateError::SwapFailed("invalid .app bundle path".to_string()))?;

    // Pre-swap recovery guard (F2): if live .app bundle is missing while an owned .old backup
    // exists, NEVER delete the backup; restore it first or return RollbackFailed.
    if !files.exists(bundle_path) {
        let backups = find_owned_backups(files, bundle_parent, actual_bundle_name);
        if let Some(first_backup) = backups.first() {
            let mut restored = false;
            let mut last_err = String::new();
            for backup in &backups {
                match retry_io(retry, || files.rename(backup, bundle_path)) {
                    Ok(()) => {
                        restored = true;
                        break;
                    }
                    Err(err) => {
                        last_err = err.to_string();
                    }
                }
            }
            if !restored {
                return Err(SelfUpdateError::rollback_failed(vec![UnrestoredBackup {
                    backup_path: first_backup.clone(),
                    target_path: bundle_path.clone(),
                    cause: last_err,
                }]));
            }
        } else {
            return Err(SelfUpdateError::SwapFailed(format!(
                "existing bundle '{actual_bundle_name}' is missing from disk"
            )));
        }
    }

    // Extract directly into same-volume staging directory inside bundle_parent (no EXDEV).
    let stage_dir = bundle_parent.join(format!(".{actual_bundle_name}.stage.{pid}"));
    if files.exists(&stage_dir) {
        let _ = retry_io(retry, || files.remove_dir_all(&stage_dir));
    }
    files.create_dir_all(&stage_dir).map_err(|e| {
        SelfUpdateError::SwapFailed(format!("failed to create bundle staging folder: {e}"))
    })?;

    let cleanup_stage = |files: &dyn FileOps| {
        if files.exists(&stage_dir) {
            let _ = retry_io(retry, || files.remove_dir_all(&stage_dir));
        }
    };

    if let Err(err) = extractor.extract_macos_bundle(&staged.zip_path, &stage_dir) {
        cleanup_stage(files);
        return Err(err);
    }

    let staged_bundle = stage_dir.join(config.macos_app_bundle);
    let staged_exe = staged_bundle
        .join("Contents")
        .join("MacOS")
        .join(config.macos_primary_exe);
    if !files.is_dir(&staged_bundle) || !files.is_file(&staged_exe) {
        cleanup_stage(files);
        return Err(SelfUpdateError::InvalidArchive(format!(
            "extracted archive does not contain {}/Contents/MacOS/{}",
            config.macos_app_bundle, config.macos_primary_exe
        )));
    }
    if let Err(err) = validate_macho_file(&staged_exe) {
        cleanup_stage(files);
        return Err(err);
    }

    let default_old = bundle_parent.join(format!("{actual_bundle_name}.old"));
    if !files.exists(bundle_path) {
        cleanup_stage(files);
        if files.exists(&default_old) {
            return Err(SelfUpdateError::rollback_failed(vec![UnrestoredBackup {
                backup_path: default_old,
                target_path: bundle_path.clone(),
                cause: "live bundle missing before backup".to_string(),
            }]));
        }
        return Err(SelfUpdateError::SwapFailed(format!(
            "existing bundle '{actual_bundle_name}' is missing from disk"
        )));
    }
    let backup_path = if files.exists(&default_old) {
        if retry_io(retry, || files.remove_dir_all(&default_old)).is_ok() {
            default_old
        } else {
            bundle_parent.join(format!("{actual_bundle_name}.old.{pid}"))
        }
    } else {
        default_old
    };

    if let Err(err) = retry_io(retry, || files.rename(bundle_path, &backup_path)) {
        cleanup_stage(files);
        return Err(SelfUpdateError::SwapFailed(format!(
            "failed backing up {actual_bundle_name}: {err}"
        )));
    }

    if let Err(err) = retry_io(retry, || files.rename(&staged_bundle, bundle_path)) {
        let rb = retry_io(retry, || files.rename(&backup_path, bundle_path));
        cleanup_stage(files);
        if let Err(rb_err) = rb {
            return Err(SelfUpdateError::rollback_failed(vec![UnrestoredBackup {
                backup_path,
                target_path: bundle_path.clone(),
                cause: rb_err.to_string(),
            }]));
        }
        return Err(SelfUpdateError::SwapFailed(format!(
            "failed placing updated {actual_bundle_name}: {err}"
        )));
    }

    if let Err(launch_err) = launcher.open_macos_bundle(bundle_path, &config.relaunch_args) {
        if files.exists(bundle_path)
            && retry_io(retry, || files.remove_dir_all(bundle_path)).is_err()
        {
            let aside = stage_dir.join("failed-bundle");
            let _ = retry_io(retry, || files.rename(bundle_path, &aside));
        }
        let rb = retry_io(retry, || files.rename(&backup_path, bundle_path));
        cleanup_stage(files);
        if let Err(rb_err) = rb {
            return Err(SelfUpdateError::rollback_failed(vec![UnrestoredBackup {
                backup_path,
                target_path: bundle_path.clone(),
                cause: rb_err.to_string(),
            }]));
        }
        return Err(launch_err);
    }

    cleanup_stage(files);
    let _ = files.remove_dir_all(&staged.staging_dir);
    Ok(())
}

/// Synchronously re-hashes the staged archive, validates archive safety, swaps binary/bundle in
/// place with full retry backoff and rollback, and relaunches the updated application.
#[allow(clippy::too_many_arguments)]
pub fn apply_staged_update_with(
    config: &SelfUpdateConfig,
    platform: TargetPlatform,
    staged: &StagedUpdate,
    pid: u32,
    cwd: Option<&Path>,
    retry: RetryPolicy,
    files: &dyn FileOps,
    extractor: &dyn Extractor,
    launcher: &dyn Launcher,
) -> Result<(), SelfUpdateError> {
    if !files.is_file(&staged.zip_path) {
        return Err(SelfUpdateError::StagedArchiveMissing(
            staged.zip_path.clone(),
        ));
    }

    // Mandatory pre-extraction SHA-256 re-hash (protects against tampering while waiting on Later).
    let current_hash = hash_file_sha256(&staged.zip_path)?;
    if current_hash != staged.sha256_hex {
        return Err(SelfUpdateError::ChecksumMismatch(
            "staged update archive changed on disk before install".to_string(),
        ));
    }

    // Re-validate ZIP safety immediately before extraction.
    let _ = validate_zip_archive(&staged.zip_path)?;

    match platform {
        TargetPlatform::Windows => {
            apply_windows_swap(config, staged, pid, cwd, retry, files, launcher)
        }
        TargetPlatform::MacOs => {
            apply_macos_swap(config, staged, pid, retry, files, extractor, launcher)
        }
        TargetPlatform::Other => Err(SelfUpdateError::SwapFailed(
            "in-app updates are not supported on this platform".to_string(),
        )),
    }
}

// ------------------------------------ Exact-name-only startup cleanup

fn is_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn owned_windows_backup_base<'a>(
    entry_name: &str,
    actual_primary_name: &'a str,
    companions: &'a [&'a str],
) -> Option<&'a str> {
    for base in std::iter::once(actual_primary_name).chain(companions.iter().copied()) {
        if let Some(rest) = entry_name.strip_prefix(base)
            && (rest == ".old" || rest.strip_prefix(".old.").is_some_and(is_ascii_digits))
        {
            return Some(base);
        }
    }
    None
}

fn is_owned_windows_temp_entry(
    entry_name: &str,
    actual_primary_name: &str,
    companions: &[&str],
) -> bool {
    if entry_name
        .strip_prefix(WRITE_PROBE_PREFIX)
        .is_some_and(is_ascii_digits)
    {
        return true;
    }
    for base in std::iter::once(actual_primary_name).chain(companions.iter().copied()) {
        if let Some(rest) = entry_name.strip_prefix(base)
            && rest.strip_prefix(".new.").is_some_and(is_ascii_digits)
        {
            return true;
        }
    }
    false
}

fn is_owned_macos_backup_entry(entry_name: &str, actual_bundle_name: &str) -> bool {
    entry_name
        .strip_prefix(actual_bundle_name)
        .is_some_and(|rest| {
            rest == ".old" || rest.strip_prefix(".old.").is_some_and(is_ascii_digits)
        })
}

fn is_owned_macos_temp_entry(entry_name: &str, actual_bundle_name: &str) -> bool {
    if entry_name
        .strip_prefix(WRITE_PROBE_PREFIX)
        .is_some_and(is_ascii_digits)
    {
        return true;
    }
    if let Some(rest) = entry_name.strip_prefix('.')
        && let Some(after_bundle) = rest.strip_prefix(actual_bundle_name)
        && after_bundle
            .strip_prefix(".stage.")
            .is_some_and(is_ascii_digits)
    {
        return true;
    }
    false
}

fn is_other_pid_staging_entry(entry_name: &str, current_pid: u32) -> bool {
    let Some(rest) = entry_name.strip_prefix("pid-") else {
        return false;
    };
    let Some((digits, after_dash)) = rest.split_once("-v") else {
        return false;
    };
    if !is_ascii_digits(digits) || after_dash.is_empty() {
        return false;
    }
    digits.parse::<u32>().ok() != Some(current_pid)
}

/// Runs exact-name-only cleanup of updater-owned backup/staging artifacts after the configured
/// settle delay. Never globs unrelated user files in `exe_dir` or `bundle_parent`, and never
/// deletes a `.old` / `.old.<digits>` backup when its live target binary or bundle is missing.
pub fn run_startup_cleanup_with(
    config: &SelfUpdateConfig,
    platform: TargetPlatform,
    exe_path: &Path,
    current_pid: u32,
    retry: RetryPolicy,
    files: &dyn FileOps,
) {
    if !retry.cleanup_settle_delay.is_zero() {
        std::thread::sleep(retry.cleanup_settle_delay);
    }

    match platform {
        TargetPlatform::Windows => {
            if let (Some(exe_dir), Some(actual_primary)) = (
                exe_path.parent().filter(|p| !p.as_os_str().is_empty()),
                exe_path.file_name().and_then(|n| n.to_str()),
            ) && let Ok(names) = files.read_dir_names(exe_dir)
            {
                for name in names {
                    if let Some(base) = owned_windows_backup_base(
                        &name,
                        actual_primary,
                        config.windows_companion_exes,
                    ) {
                        if !files.exists(&exe_dir.join(base)) {
                            continue;
                        }
                        let target = exe_dir.join(&name);
                        let _ = retry_io(retry, || files.remove_file(&target));
                    } else if is_owned_windows_temp_entry(
                        &name,
                        actual_primary,
                        config.windows_companion_exes,
                    ) {
                        let target = exe_dir.join(&name);
                        let _ = retry_io(retry, || files.remove_file(&target));
                    }
                }
            }
        }
        TargetPlatform::MacOs => {
            if let Ok(bundle) = resolve_macos_bundle(exe_path)
                && let Ok(names) = files.read_dir_names(&bundle.bundle_parent)
            {
                for name in names {
                    let remove_allowed =
                        if is_owned_macos_backup_entry(&name, &bundle.actual_bundle_name) {
                            files.exists(&bundle.bundle_path)
                        } else {
                            is_owned_macos_temp_entry(&name, &bundle.actual_bundle_name)
                        };
                    if remove_allowed {
                        let target = bundle.bundle_parent.join(&name);
                        if files.is_dir(&target) {
                            let _ = retry_io(retry, || files.remove_dir_all(&target));
                        } else {
                            let _ = retry_io(retry, || files.remove_file(&target));
                        }
                    }
                }
            }
        }
        TargetPlatform::Other => {}
    }

    let staging_root = config.data_dir.join(UPDATE_STAGING_DIR_NAME);
    if files.is_dir(&staging_root)
        && let Ok(names) = files.read_dir_names(&staging_root)
    {
        for name in names {
            if is_other_pid_staging_entry(&name, current_pid) {
                let target = staging_root.join(&name);
                if files.is_dir(&target) {
                    let _ = retry_io(retry, || files.remove_dir_all(&target));
                } else {
                    let _ = retry_io(retry, || files.remove_file(&target));
                }
            }
        }
        if let Ok(remaining) = files.read_dir_names(&staging_root)
            && remaining.is_empty()
        {
            let _ = retry_io(retry, || files.remove_dir_all(&staging_root));
        }
    }
}

/// Spawns the detached `nem-update-cleanup` background thread with the production 3s settle delay.
#[allow(dead_code)] // Called by production app startup (skipped in #[cfg(test)] / --demo-state / --shot)
pub fn spawn_startup_cleanup(config: SelfUpdateConfig) {
    let Ok(exe_path) = std::env::current_exe() else {
        return;
    };
    let platform = TargetPlatform::current();
    let pid = std::process::id();
    let _ = std::thread::Builder::new()
        .name("nem-update-cleanup".to_string())
        .spawn(move || {
            let files = RealFileOps;
            run_startup_cleanup_with(
                &config,
                platform,
                &exe_path,
                pid,
                RetryPolicy::production_cleanup(),
                &files,
            );
        });
}

// ---------------------------------------------- Thin real OS adapters

struct UreqHopClient {
    agent: ureq::Agent,
}

impl UreqHopClient {
    fn new() -> Self {
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .root_certs(RootCerts::WebPki)
            .unversioned_rustls_crypto_provider(provider)
            .build();

        let agent = ureq::Agent::config_builder()
            .tls_config(tls)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .http_status_as_error(false)
            .timeout_resolve(Some(Duration::from_secs(5)))
            .timeout_connect(Some(Duration::from_secs(5)))
            .timeout_per_read(Some(SOCKET_IO_TIMEOUT))
            .timeout_per_write(Some(SOCKET_IO_TIMEOUT))
            .build()
            .into();
        Self { agent }
    }
}

impl HttpHopClient for UreqHopClient {
    fn get_hop(
        &self,
        url: &Url,
        user_agent: &str,
        timeout: Duration,
    ) -> Result<HttpHopResponse, SelfUpdateError> {
        let resp = self
            .agent
            .get(url.as_str())
            .header("User-Agent", user_agent)
            .config()
            .timeout_global(Some(timeout))
            .build()
            .call()
            .map_err(|e| SelfUpdateError::Network(e.to_string()))?;

        let status = resp.status().as_u16();
        let location = resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let content_length = resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());
        let body: Box<dyn Read + Send> = Box::new(resp.into_body().into_reader());
        Ok(HttpHopResponse {
            status,
            location,
            content_length,
            body,
        })
    }
}

pub struct UreqTransport {
    user_agent: String,
    client: UreqHopClient,
}

impl UreqTransport {
    pub fn new(user_agent: String) -> Self {
        Self {
            user_agent,
            client: UreqHopClient::new(),
        }
    }
}

impl Transport for UreqTransport {
    fn get_stream(
        &self,
        url: &str,
        timeout: Duration,
        max_bytes: u64,
        cancel: &AtomicBool,
    ) -> Result<(Box<dyn Read + Send>, Option<u64>), SelfUpdateError> {
        fetch_stream_with_redirects(
            &self.client,
            url,
            &self.user_agent,
            timeout,
            max_bytes,
            cancel,
        )
    }
}

pub struct RealFileOps;

impl FileOps for RealFileOps {
    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }

    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }

    fn read_dir_names(&self, dir: &Path) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if let Some(name) = entry.file_name().to_str() {
                names.push(name.to_string());
            }
        }
        Ok(names)
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        fs::create_dir_all(path)
    }

    fn probe_writable(&self, dir: &Path, probe_name: &str) -> io::Result<()> {
        let probe_path = dir.join(probe_name);
        if probe_path.exists() {
            let _ = fs::remove_file(&probe_path);
        }
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe_path)?;
        drop(file);
        let _ = fs::remove_file(&probe_path);
        Ok(())
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        fs::remove_dir_all(path)
    }

    fn copy_stream(&self, src: &mut dyn Read, dst: &Path) -> io::Result<u64> {
        let mut out = File::create(dst)?;
        let n = io::copy(src, &mut out)?;
        out.sync_all()?;
        Ok(n)
    }
}

pub struct RealExtractor;

impl Extractor for RealExtractor {
    fn extract_macos_bundle(
        &self,
        zip_path: &Path,
        stage_dir: &Path,
    ) -> Result<(), SelfUpdateError> {
        #[cfg(target_os = "macos")]
        {
            let status = Command::new("/usr/bin/ditto")
                .args(["-x", "-k"])
                .arg(zip_path)
                .arg(stage_dir)
                .status()
                .map_err(|e| {
                    SelfUpdateError::InvalidArchive(format!("failed to launch ditto: {e}"))
                })?;
            if status.success() {
                Ok(())
            } else {
                Err(SelfUpdateError::InvalidArchive(format!(
                    "ditto extraction exited with status {status}"
                )))
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (zip_path, stage_dir);
            Err(SelfUpdateError::SwapFailed(
                "macOS bundle extraction requires macOS".to_string(),
            ))
        }
    }
}

pub struct RealLauncher;

impl Launcher for RealLauncher {
    fn spawn_windows(
        &self,
        exe_path: &Path,
        args: &[String],
        cwd: Option<&Path>,
    ) -> Result<(), SelfUpdateError> {
        let mut cmd = Command::new(exe_path);
        cmd.args(args);
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        cmd.spawn()
            .map(|_| ())
            .map_err(|e| SelfUpdateError::LaunchFailed(e.to_string()))
    }

    fn open_macos_bundle(
        &self,
        full_bundle_path: &Path,
        args: &[String],
    ) -> Result<(), SelfUpdateError> {
        let mut cmd = Command::new("/usr/bin/open");
        cmd.arg("-n").arg(full_bundle_path);
        if !args.is_empty() {
            cmd.arg("--args").args(args);
        }
        let status = cmd
            .status()
            .map_err(|e| SelfUpdateError::LaunchFailed(format!("failed to invoke open: {e}")))?;
        if status.success() {
            Ok(())
        } else {
            Err(SelfUpdateError::LaunchFailed(format!(
                "open exited with status {status}"
            )))
        }
    }
}

// ---------------------------------------------------------------- unit tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use zip::CompressionMethod;
    use zip::write::SimpleFileOptions;

    static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "nem_self_update_{tag}_{}_{}_{seq}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_valid_pe(tag: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; 0x80 + tag.len()];
        buf[0] = b'M';
        buf[1] = b'Z';
        let e_lfanew: u32 = 0x40;
        buf[0x3c..0x40].copy_from_slice(&e_lfanew.to_le_bytes());
        buf[0x40..0x44].copy_from_slice(b"PE\0\0");
        buf[0x80..0x80 + tag.len()].copy_from_slice(tag);
        buf
    }

    fn make_valid_macho(magic: [u8; 4], tag: &[u8]) -> Vec<u8> {
        let mut buf = Vec::with_capacity(4 + tag.len());
        buf.extend_from_slice(&magic);
        buf.extend_from_slice(tag);
        buf
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(bytes);
        encode_hex_lower(&h.finalize())
    }

    fn build_zip_bytes(entries: &[(&str, &[u8], CompressionMethod)]) -> Vec<u8> {
        let mut cursor = io::Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut cursor);
            for (name, data, method) in entries {
                let opts = SimpleFileOptions::default().compression_method(*method);
                zw.start_file(*name, opts).unwrap();
                zw.write_all(data).unwrap();
            }
            zw.finish().unwrap();
        }
        cursor.into_inner()
    }

    fn build_zip_with_symlink(link_name: &str, target: &str) -> Vec<u8> {
        let mut cursor = io::Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut cursor);
            let opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored)
                .unix_permissions(0o120777);
            zw.add_symlink(link_name, target, opts).unwrap();
            zw.finish().unwrap();
        }
        cursor.into_inner()
    }

    fn test_config(data_dir: PathBuf, companions: &'static [&'static str]) -> SelfUpdateConfig {
        SelfUpdateConfig {
            repo_name: "Nem-Blitz-Caller",
            app_display_name: "Nem: Blitz Caller",
            windows_zip_pattern: "NemBlitzCaller-v{version}-windows-x64.zip",
            macos_zip_pattern: "NemBlitzCaller-v{version}-macOS-Universal.zip",
            windows_primary_exe: "NemBlitzCaller.exe",
            windows_companion_exes: companions,
            macos_app_bundle: "Nem Blitz Caller.app",
            macos_primary_exe: "NemBlitzCaller",
            data_dir,
            user_agent: "Nem-Blitz-Caller/0.9.2".to_string(),
            relaunch_args: Vec::new(),
        }
    }

    fn instant_retry(max_attempts: usize) -> RetryPolicy {
        RetryPolicy {
            max_attempts,
            base_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
            cleanup_settle_delay: Duration::ZERO,
        }
    }

    // --- Mock seams ---

    struct StubHopReply {
        status: u16,
        location: Option<String>,
        content_length: Option<u64>,
        body: Vec<u8>,
    }

    struct StubHopClient {
        replies: Mutex<VecDeque<StubHopReply>>,
        requested_urls: Mutex<Vec<String>>,
    }

    impl StubHopClient {
        fn new(replies: Vec<StubHopReply>) -> Self {
            Self {
                replies: Mutex::new(replies.into()),
                requested_urls: Mutex::new(Vec::new()),
            }
        }
    }

    impl HttpHopClient for StubHopClient {
        fn get_hop(
            &self,
            url: &Url,
            _user_agent: &str,
            _timeout: Duration,
        ) -> Result<HttpHopResponse, SelfUpdateError> {
            self.requested_urls.lock().unwrap().push(url.to_string());
            let reply =
                self.replies.lock().unwrap().pop_front().ok_or_else(|| {
                    SelfUpdateError::Network("unexpected extra request".to_string())
                })?;
            Ok(HttpHopResponse {
                status: reply.status,
                location: reply.location,
                content_length: reply.content_length,
                body: Box::new(io::Cursor::new(reply.body)),
            })
        }
    }

    type StreamFactory = Box<
        dyn Fn(&str) -> Result<(Box<dyn Read + Send>, Option<u64>), SelfUpdateError> + Send + Sync,
    >;

    struct FnTransport(StreamFactory);

    impl Transport for FnTransport {
        fn get_stream(
            &self,
            url: &str,
            _timeout: Duration,
            _max_bytes: u64,
            cancel: &AtomicBool,
        ) -> Result<(Box<dyn Read + Send>, Option<u64>), SelfUpdateError> {
            if cancel.load(Ordering::Acquire) {
                return Err(SelfUpdateError::Cancelled);
            }
            (self.0)(url)
        }
    }

    struct FaultRule {
        op: &'static str,
        path_suffix: String,
        remaining_failures: usize,
        permanent: bool,
        kind: io::ErrorKind,
    }

    #[derive(Default)]
    struct FaultFileOps {
        rules: Mutex<Vec<FaultRule>>,
        fail_probe: bool,
    }

    impl FaultFileOps {
        fn fail_transient(&self, op: &'static str, path_suffix: &str, times: usize) {
            self.rules.lock().unwrap().push(FaultRule {
                op,
                path_suffix: path_suffix.to_string(),
                remaining_failures: times,
                permanent: false,
                kind: io::ErrorKind::PermissionDenied,
            });
        }

        fn fail_permanent(&self, op: &'static str, path_suffix: &str) {
            self.rules.lock().unwrap().push(FaultRule {
                op,
                path_suffix: path_suffix.to_string(),
                remaining_failures: 0,
                permanent: true,
                kind: io::ErrorKind::PermissionDenied,
            });
        }

        fn maybe_fail(&self, op: &'static str, path: &Path) -> io::Result<()> {
            let s = path.to_string_lossy();
            let mut rules = self.rules.lock().unwrap();
            for rule in rules.iter_mut() {
                if rule.op == op && s.ends_with(&rule.path_suffix) {
                    if rule.permanent {
                        return Err(io::Error::new(rule.kind, format!("injected {op} fault")));
                    }
                    if rule.remaining_failures > 0 {
                        rule.remaining_failures -= 1;
                        return Err(io::Error::new(rule.kind, format!("transient {op} fault")));
                    }
                }
            }
            Ok(())
        }
    }

    impl FileOps for FaultFileOps {
        fn exists(&self, path: &Path) -> bool {
            RealFileOps.exists(path)
        }
        fn is_dir(&self, path: &Path) -> bool {
            RealFileOps.is_dir(path)
        }
        fn is_file(&self, path: &Path) -> bool {
            RealFileOps.is_file(path)
        }
        fn read_dir_names(&self, dir: &Path) -> io::Result<Vec<String>> {
            RealFileOps.read_dir_names(dir)
        }
        fn create_dir_all(&self, path: &Path) -> io::Result<()> {
            RealFileOps.create_dir_all(path)
        }
        fn probe_writable(&self, dir: &Path, probe_name: &str) -> io::Result<()> {
            if self.fail_probe {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "read-only directory",
                ));
            }
            RealFileOps.probe_writable(dir, probe_name)
        }
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            self.maybe_fail("rename_from", from)?;
            self.maybe_fail("rename_to", to)?;
            RealFileOps.rename(from, to)
        }
        fn remove_file(&self, path: &Path) -> io::Result<()> {
            self.maybe_fail("remove_file", path)?;
            RealFileOps.remove_file(path)
        }
        fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
            self.maybe_fail("remove_dir_all", path)?;
            RealFileOps.remove_dir_all(path)
        }
        fn copy_stream(&self, src: &mut dyn Read, dst: &Path) -> io::Result<u64> {
            RealFileOps.copy_stream(src, dst)
        }
    }

    struct FakeExtractor {
        recorded_stage_dirs: Mutex<Vec<PathBuf>>,
        bundle_name: String,
        exe_name: String,
        macho_bytes: Vec<u8>,
        fail: bool,
    }

    impl Extractor for FakeExtractor {
        fn extract_macos_bundle(
            &self,
            _zip_path: &Path,
            stage_dir: &Path,
        ) -> Result<(), SelfUpdateError> {
            self.recorded_stage_dirs
                .lock()
                .unwrap()
                .push(stage_dir.to_path_buf());
            if self.fail {
                return Err(SelfUpdateError::InvalidArchive("ditto failed".to_string()));
            }
            let macos_dir = stage_dir
                .join(&self.bundle_name)
                .join("Contents")
                .join("MacOS");
            fs::create_dir_all(&macos_dir).unwrap();
            fs::write(macos_dir.join(&self.exe_name), &self.macho_bytes).unwrap();
            Ok(())
        }
    }

    type WindowsCall = (PathBuf, Vec<String>, Option<PathBuf>);
    type MacOsCall = (PathBuf, Vec<String>);

    #[derive(Default)]
    struct FakeLauncher {
        windows_calls: Mutex<Vec<WindowsCall>>,
        macos_calls: Mutex<Vec<MacOsCall>>,
        fail_launch: bool,
    }

    impl Launcher for FakeLauncher {
        fn spawn_windows(
            &self,
            exe_path: &Path,
            args: &[String],
            cwd: Option<&Path>,
        ) -> Result<(), SelfUpdateError> {
            self.windows_calls.lock().unwrap().push((
                exe_path.to_path_buf(),
                args.to_vec(),
                cwd.map(Path::to_path_buf),
            ));
            if self.fail_launch {
                return Err(SelfUpdateError::LaunchFailed(
                    "simulated AV block on spawn".to_string(),
                ));
            }
            Ok(())
        }

        fn open_macos_bundle(
            &self,
            full_bundle_path: &Path,
            args: &[String],
        ) -> Result<(), SelfUpdateError> {
            self.macos_calls
                .lock()
                .unwrap()
                .push((full_bundle_path.to_path_buf(), args.to_vec()));
            if self.fail_launch {
                return Err(SelfUpdateError::LaunchFailed(
                    "simulated open -n failure".to_string(),
                ));
            }
            Ok(())
        }
    }

    // --- 1. SHA256SUMS.txt & API digest ---

    #[test]
    fn sha256sums_parsing_valid_malformed_missing_and_conflicting_duplicates() {
        let h1 = "a".repeat(64);
        let h2 = "b".repeat(64);
        let valid = format!(
            "\u{feff}{h1}  NemBlitzCaller-v1.0.0-windows-x64.zip\r\n{h2}  NemBlitzCaller-v1.0.0-macOS-Universal.zip\n"
        );
        assert_eq!(
            parse_sha256sums(&valid, "NemBlitzCaller-v1.0.0-windows-x64.zip").unwrap(),
            h1
        );
        assert_eq!(
            parse_sha256sums(&valid, "NemBlitzCaller-v1.0.0-macOS-Universal.zip").unwrap(),
            h2
        );

        // Identical duplicate is acceptable.
        let same_dup = format!("{h1}  app.zip\n{h1}  app.zip\n");
        assert_eq!(parse_sha256sums(&same_dup, "app.zip").unwrap(), h1);

        // Missing target fails closed.
        assert!(matches!(
            parse_sha256sums(&valid, "missing.zip"),
            Err(SelfUpdateError::ChecksumMismatch(_))
        ));

        // Conflicting duplicate fails closed.
        let conflict = format!("{h1}  app.zip\n{h2}  app.zip\n");
        assert!(matches!(
            parse_sha256sums(&conflict, "app.zip"),
            Err(SelfUpdateError::ChecksumMismatch(_))
        ));

        // Malformed lines fail closed.
        let upper = "A".repeat(64);
        for bad in [
            format!("{h1} app.zip\n"),       // single space
            format!("{h1}   app.zip\n"),     // three spaces
            format!("{upper}  app.zip\n"),   // uppercase hex
            "short  app.zip\n".to_string(),  // short hex
            format!("{h1}  dir/app.zip\n"),  // slash
            format!("{h1}  dir\\app.zip\n"), // backslash
            format!("{h1}  ..\n"),           // traversal
            format!("{h1}  app.zip\n\n"),    // empty line
            "".to_string(),                  // empty file
        ] {
            assert!(
                parse_sha256sums(&bad, "app.zip").is_err(),
                "expected reject for {bad:?}"
            );
        }
    }

    #[test]
    fn api_digest_crosscheck_match_mismatch_malformed_and_missing() {
        let expected = "0123456789abcdef".repeat(4);
        assert!(verify_api_digest_matches(&expected, None).is_ok());
        assert!(verify_api_digest_matches(&expected, Some(&format!("sha256:{expected}"))).is_ok());
        assert!(
            verify_api_digest_matches(
                &expected,
                Some(&format!("sha256:{}", expected.to_uppercase()))
            )
            .is_ok()
        );

        let wrong = "f".repeat(64);
        assert!(matches!(
            verify_api_digest_matches(&expected, Some(&format!("sha256:{wrong}"))),
            Err(SelfUpdateError::ChecksumMismatch(_))
        ));
        for bad in ["md5:1234", "sha256:abcd", "sha256:zzzz", &expected] {
            assert!(
                verify_api_digest_matches(&expected, Some(bad)).is_err(),
                "expected reject for {bad:?}"
            );
        }
    }

    // --- 2. Hop-0 & redirect allowlist ---

    #[test]
    fn asset_hop0_and_redirect_validation_enforces_allowlist_and_hop_limit() {
        let good_hop0 = "https://github.com/Nemreaper/Nem-Blitz-Caller/releases/download/v1.0.0/NemBlitzCaller-v1.0.0-windows-x64.zip";
        assert!(
            validate_asset_hop0_url(
                good_hop0,
                "Nem-Blitz-Caller",
                "1.0.0",
                "NemBlitzCaller-v1.0.0-windows-x64.zip"
            )
            .is_ok()
        );

        for bad_hop0 in [
            "http://github.com/Nemreaper/Nem-Blitz-Caller/releases/download/v1.0.0/NemBlitzCaller-v1.0.0-windows-x64.zip",
            "https://objects.githubusercontent.com/Nemreaper/Nem-Blitz-Caller/releases/download/v1.0.0/NemBlitzCaller-v1.0.0-windows-x64.zip",
            "https://github.com/Nemreaper/Nem-Blitz-Caller/releases/download/v1.0.0/NemBlitzCaller-v1.0.0-windows-x64.zip?sig=1",
            "https://github.com/Nemreaper/Nem-Blitz-Caller/releases/download/v1.0.0/NemBlitzCaller-v1.0.0-windows-x64.zip#frag",
            "https://github.com/Other/Nem-Blitz-Caller/releases/download/v1.0.0/NemBlitzCaller-v1.0.0-windows-x64.zip",
            "https://github.com:443/Nemreaper/Nem-Blitz-Caller/releases/download/v1.0.0/NemBlitzCaller-v1.0.0-windows-x64.zip",
            "https://user:pass@github.com/Nemreaper/Nem-Blitz-Caller/releases/download/v1.0.0/NemBlitzCaller-v1.0.0-windows-x64.zip",
            "https://github.com/Nemreaper/Nem-Blitz-Caller/releases/download/v1.0.0/../other.zip",
        ] {
            assert!(
                validate_asset_hop0_url(
                    bad_hop0,
                    "Nem-Blitz-Caller",
                    "1.0.0",
                    "NemBlitzCaller-v1.0.0-windows-x64.zip"
                )
                .is_err(),
                "expected hop-0 reject for {bad_hop0:?}"
            );
        }

        // Redirect hops allow CDN hosts with signed query strings.
        let base = Url::parse(good_hop0).unwrap();
        let hop1 = resolve_asset_redirect_hop(
            &base,
            "https://objects.githubusercontent.com/github-production-release-asset/123?X-Amz-Signature=abc",
            1,
        )
        .unwrap();
        assert_eq!(hop1.host_str(), Some("objects.githubusercontent.com"));
        let hop2 = resolve_asset_redirect_hop(
            &hop1,
            "https://release-assets.githubusercontent.com/dl/456?token=xyz",
            2,
        )
        .unwrap();
        assert_eq!(
            hop2.host_str(),
            Some("release-assets.githubusercontent.com")
        );

        // > 5 hops rejected.
        assert!(resolve_asset_redirect_hop(&base, "https://github.com/ok", 6).is_err());

        // Disallowed redirect targets rejected.
        for bad_redir in [
            "http://objects.githubusercontent.com/downgrade",
            "https://evil.example/payload.zip",
            "https://api.github.com/not-asset-host",
            "https://objects.githubusercontent.com:8443/asset",
            "https://user@objects.githubusercontent.com/asset",
            "https://127.0.0.1/asset",
            "https://[::1]/asset",
            "https://objects.githubusercontent.com/a/../../b",
            "https://objects.githubusercontent.com/bad\nheader",
            "",
        ] {
            assert!(
                resolve_asset_redirect_hop(&base, bad_redir, 1).is_err(),
                "expected redirect reject for {bad_redir:?}"
            );
        }

        // Multi-hop fetch_stream_with_redirects succeeds on allowed CDN chain and blocks evil hop.
        let cancel = AtomicBool::new(false);
        let client = StubHopClient::new(vec![
            StubHopReply {
                status: 302,
                location: Some(
                    "https://objects.githubusercontent.com/bucket/item?sig=1".to_string(),
                ),
                content_length: None,
                body: Vec::new(),
            },
            StubHopReply {
                status: 307,
                location: Some(
                    "https://release-assets.githubusercontent.com/file?sig=2".to_string(),
                ),
                content_length: None,
                body: Vec::new(),
            },
            StubHopReply {
                status: 200,
                location: None,
                content_length: Some(5),
                body: b"hello".to_vec(),
            },
        ]);
        let (mut r, len) = fetch_stream_with_redirects(
            &client,
            good_hop0,
            "Nem-Blitz-Caller/0.9.2",
            Duration::from_secs(5),
            1024,
            &cancel,
        )
        .unwrap();
        assert_eq!(len, Some(5));
        let mut got = Vec::new();
        r.read_to_end(&mut got).unwrap();
        assert_eq!(got, b"hello");
        assert_eq!(client.requested_urls.lock().unwrap().len(), 3);

        // Evil redirect stops BEFORE issuing a second request.
        let evil_client = StubHopClient::new(vec![StubHopReply {
            status: 302,
            location: Some("https://evil.example/file.zip".to_string()),
            content_length: None,
            body: Vec::new(),
        }]);
        assert!(
            fetch_stream_with_redirects(
                &evil_client,
                good_hop0,
                "Nem-Blitz-Caller/0.9.2",
                Duration::from_secs(5),
                1024,
                &cancel,
            )
            .is_err()
        );
        assert_eq!(evil_client.requested_urls.lock().unwrap().len(), 1);

        // > 5 redirects fails cleanly.
        let loop_client = StubHopClient::new(
            (0..=MAX_ASSET_REDIRECT_HOPS)
                .map(|_| StubHopReply {
                    status: 302,
                    location: Some(good_hop0.to_string()),
                    content_length: None,
                    body: Vec::new(),
                })
                .collect(),
        );
        assert!(
            fetch_stream_with_redirects(
                &loop_client,
                good_hop0,
                "Nem-Blitz-Caller/0.9.2",
                Duration::from_secs(5),
                1024,
                &cancel,
            )
            .is_err()
        );
    }

    // --- 3. Download caps, per-PID staging, cancel, checksum cleanup & D2 ---

    #[test]
    fn download_enforces_caps_per_pid_staging_cancellation_and_checksum_cleanup() {
        let root = unique_temp_dir("download");
        let data_dir = root.join("data");
        let exe_path = root.join("app").join("NemBlitzCaller.exe");
        fs::create_dir_all(exe_path.parent().unwrap()).unwrap();
        fs::write(&exe_path, make_valid_pe(b"v0.9.2")).unwrap();

        let cfg = test_config(data_dir.clone(), &[]);
        let files = RealFileOps;
        let zip_bytes = build_zip_bytes(&[(
            "NemBlitzCaller.exe",
            &make_valid_pe(b"v1.0.0"),
            CompressionMethod::Deflated,
        )]);
        let zip_hash = sha256_hex(&zip_bytes);
        let sums_ok = format!("{zip_hash}  NemBlitzCaller-v1.0.0-windows-x64.zip\n");

        // (a) SHA256SUMS.txt > 64 KiB rejected and staging dir cleaned.
        let big_sums = vec![b'a'; (MAX_SHA256SUMS_BYTES as usize) + 16];
        let t_big_sums = FnTransport(Box::new(move |_| {
            Ok((Box::new(io::Cursor::new(big_sums.clone())), None))
        }));
        let cancel = AtomicBool::new(false);
        assert!(
            download_and_stage_with(
                &cfg,
                TargetPlatform::Windows,
                "1.0.0",
                &[],
                &exe_path,
                4242,
                &t_big_sums,
                &files,
                &cancel,
                |_| {},
                || {},
            )
            .is_err()
        );
        assert!(
            !data_dir
                .join(UPDATE_STAGING_DIR_NAME)
                .join("pid-4242-v1.0.0")
                .exists()
        );

        // (b) ZIP > 64 MiB (Content-Length header) rejected and staging dir cleaned.
        let sums_for_cl = sums_ok.clone();
        let t_big_zip = FnTransport(Box::new(move |url| {
            if url.ends_with("SHA256SUMS.txt") {
                Ok((
                    Box::new(io::Cursor::new(sums_for_cl.as_bytes().to_vec())),
                    Some(sums_for_cl.len() as u64),
                ))
            } else {
                Ok((
                    Box::new(io::Cursor::new(Vec::new())),
                    Some(MAX_ARCHIVE_BYTES + 1),
                ))
            }
        }));
        assert!(
            download_and_stage_with(
                &cfg,
                TargetPlatform::Windows,
                "1.0.0",
                &[],
                &exe_path,
                4243,
                &t_big_zip,
                &files,
                &cancel,
                |_| {},
                || {},
            )
            .is_err()
        );
        assert!(
            !data_dir
                .join(UPDATE_STAGING_DIR_NAME)
                .join("pid-4243-v1.0.0")
                .exists()
        );

        // (c) Mid-stream cancel cleans up .part and staging dir.
        struct CancellingReader {
            chunks_left: usize,
            cancel_flag: Arc<AtomicBool>,
        }
        impl Read for CancellingReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.chunks_left == 0 {
                    return Ok(0);
                }
                self.chunks_left -= 1;
                buf[0] = b'x';
                if self.chunks_left == 1 {
                    self.cancel_flag.store(true, Ordering::Release);
                }
                Ok(1)
            }
        }
        let cancel_arc = Arc::new(AtomicBool::new(false));
        let cancel_for_reader = Arc::clone(&cancel_arc);
        let sums_for_cancel = sums_ok.clone();
        let t_cancel = FnTransport(Box::new(move |url| {
            if url.ends_with("SHA256SUMS.txt") {
                Ok((
                    Box::new(io::Cursor::new(sums_for_cancel.as_bytes().to_vec())),
                    None,
                ))
            } else {
                Ok((
                    Box::new(CancellingReader {
                        chunks_left: 3,
                        cancel_flag: Arc::clone(&cancel_for_reader),
                    }),
                    Some(1024),
                ))
            }
        }));
        let err = download_and_stage_with(
            &cfg,
            TargetPlatform::Windows,
            "1.0.0",
            &[],
            &exe_path,
            4244,
            &t_cancel,
            &files,
            &cancel_arc,
            |_| {},
            || {},
        )
        .unwrap_err();
        assert_eq!(err, SelfUpdateError::Cancelled);
        assert!(
            !data_dir
                .join(UPDATE_STAGING_DIR_NAME)
                .join("pid-4244-v1.0.0")
                .exists()
        );

        // (d) SHA-256 mismatch deletes staging dir before opening archive.
        let bad_sums = format!(
            "{}  NemBlitzCaller-v1.0.0-windows-x64.zip\n",
            "0".repeat(64)
        );
        let zip_for_bad = zip_bytes.clone();
        let t_bad_hash = FnTransport(Box::new(move |url| {
            if url.ends_with("SHA256SUMS.txt") {
                Ok((
                    Box::new(io::Cursor::new(bad_sums.as_bytes().to_vec())),
                    None,
                ))
            } else {
                Ok((
                    Box::new(io::Cursor::new(zip_for_bad.clone())),
                    Some(zip_for_bad.len() as u64),
                ))
            }
        }));
        let err = download_and_stage_with(
            &cfg,
            TargetPlatform::Windows,
            "1.0.0",
            &[],
            &exe_path,
            4245,
            &t_bad_hash,
            &files,
            &cancel,
            |_| {},
            || {},
        )
        .unwrap_err();
        assert!(matches!(err, SelfUpdateError::ChecksumMismatch(_)));
        assert!(
            !data_dir
                .join(UPDATE_STAGING_DIR_NAME)
                .join("pid-4245-v1.0.0")
                .exists()
        );

        // (e) Happy path stages under pid-<pid>-v<version>/ and reports progress + verifying.
        let sums_good = sums_ok.clone();
        let zip_good = zip_bytes.clone();
        let t_good = FnTransport(Box::new(move |url| {
            if url.ends_with("SHA256SUMS.txt") {
                Ok((
                    Box::new(io::Cursor::new(sums_good.as_bytes().to_vec())),
                    None,
                ))
            } else {
                Ok((
                    Box::new(io::Cursor::new(zip_good.clone())),
                    Some(zip_good.len() as u64),
                ))
            }
        }));
        let assets = vec![ReleaseAsset {
            name: "NemBlitzCaller-v1.0.0-windows-x64.zip".to_string(),
            browser_download_url: cfg
                .hop0_asset_url("1.0.0", "NemBlitzCaller-v1.0.0-windows-x64.zip"),
            size: zip_bytes.len() as u64,
            digest: Some(format!("sha256:{zip_hash}")),
        }];
        let mut saw_progress = false;
        let mut saw_verifying = false;
        let staged = download_and_stage_with(
            &cfg,
            TargetPlatform::Windows,
            "1.0.0",
            &assets,
            &exe_path,
            4246,
            &t_good,
            &files,
            &cancel,
            |p| {
                if p.downloaded_bytes > 0 {
                    saw_progress = true;
                }
            },
            || saw_verifying = true,
        )
        .unwrap();
        assert!(saw_progress);
        assert!(saw_verifying);
        assert_eq!(staged.sha256_hex, zip_hash);
        assert!(staged.zip_path.is_file());
        assert!(
            staged
                .staging_dir
                .ends_with(Path::new(UPDATE_STAGING_DIR_NAME).join("pid-4246-v1.0.0"))
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rehash_before_extraction_detects_tampering_and_missing_staged_zip_d2() {
        let root = unique_temp_dir("rehash_d2");
        let app_dir = root.join("app");
        let stage_dir = root
            .join("data")
            .join(UPDATE_STAGING_DIR_NAME)
            .join("pid-55-v1.0.0");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&stage_dir).unwrap();

        let original_pe = make_valid_pe(b"original");
        let exe_path = app_dir.join("NemBlitzCaller.exe");
        fs::write(&exe_path, &original_pe).unwrap();

        let zip_bytes = build_zip_bytes(&[(
            "NemBlitzCaller.exe",
            &make_valid_pe(b"new-v1"),
            CompressionMethod::Stored,
        )]);
        let zip_path = stage_dir.join("NemBlitzCaller-v1.0.0-windows-x64.zip");
        fs::write(&zip_path, &zip_bytes).unwrap();

        let cfg = test_config(root.join("data"), &[]);
        let staged = StagedUpdate {
            version: "1.0.0".to_string(),
            sha256_hex: sha256_hex(&zip_bytes),
            zip_path: zip_path.clone(),
            staging_dir: stage_dir.clone(),
            install_target: exe_path.clone(),
            companions_to_swap: Vec::new(),
        };

        let files = RealFileOps;
        let extractor = RealExtractor;
        let launcher = FakeLauncher::default();

        // 1. Tamper with staged ZIP after "Later" -> pre-extraction re-hash catches it before swap.
        let mut tampered = zip_bytes.clone();
        tampered[0] ^= 0xFF;
        fs::write(&zip_path, &tampered).unwrap();
        let err = apply_staged_update_with(
            &cfg,
            TargetPlatform::Windows,
            &staged,
            55,
            None,
            instant_retry(3),
            &files,
            &extractor,
            &launcher,
        )
        .unwrap_err();
        assert!(matches!(err, SelfUpdateError::ChecksumMismatch(_)));
        assert_eq!(fs::read(&exe_path).unwrap(), original_pe);

        // 2. D2: Missing staged ZIP after "Later" (e.g., cleaned by another instance) is retryable.
        fs::remove_file(&zip_path).unwrap();
        let err2 = apply_staged_update_with(
            &cfg,
            TargetPlatform::Windows,
            &staged,
            55,
            None,
            instant_retry(3),
            &files,
            &extractor,
            &launcher,
        )
        .unwrap_err();
        assert!(matches!(err2, SelfUpdateError::StagedArchiveMissing(_)));
        assert!(err2.is_retryable());
        assert!(err2.user_message().contains("Retry"));
        assert_eq!(fs::read(&exe_path).unwrap(), original_pe);

        let _ = fs::remove_dir_all(&root);
    }

    // --- 4. ZIP safety & actual-bytes bomb cap (SU-N8) ---

    #[test]
    fn zip_safety_validator_rejects_traversal_absolute_drive_backslash_symlinks_entry_cap_and_spoofed_bomb()
     {
        let root = unique_temp_dir("zip_safety");

        // Traversal, absolute, drive prefix, backslash.
        for (idx, bad_name) in [
            "../evil.exe",
            "sub/../../evil.exe",
            "/etc/passwd",
            "C:/Windows/evil.exe",
            "sub\\evil.exe",
        ]
        .iter()
        .enumerate()
        {
            let p = root.join(format!("bad_{idx}.zip"));
            let bytes = build_zip_bytes(&[(bad_name, b"x", CompressionMethod::Stored)]);
            fs::write(&p, bytes).unwrap();
            assert!(
                matches!(
                    validate_zip_archive(&p),
                    Err(SelfUpdateError::InvalidArchive(_))
                ),
                "expected reject for entry name {bad_name:?}"
            );
        }

        // Escaping symlinks rejected; safe intra-bundle symlink accepted.
        let bad_sym1 = root.join("sym_escape_rel.zip");
        fs::write(
            &bad_sym1,
            build_zip_with_symlink("App.app/Contents/link", "../../../etc/passwd"),
        )
        .unwrap();
        assert!(matches!(
            validate_zip_archive(&bad_sym1),
            Err(SelfUpdateError::InvalidArchive(_))
        ));

        let bad_sym2 = root.join("sym_escape_abs.zip");
        fs::write(
            &bad_sym2,
            build_zip_with_symlink("App.app/Contents/link", "/etc/passwd"),
        )
        .unwrap();
        assert!(matches!(
            validate_zip_archive(&bad_sym2),
            Err(SelfUpdateError::InvalidArchive(_))
        ));

        let good_sym = root.join("sym_ok.zip");
        fs::write(
            &good_sym,
            build_zip_with_symlink("App.app/Contents/Frameworks/Current", "A"),
        )
        .unwrap();
        assert!(validate_zip_archive(&good_sym).is_ok());

        // > 512 entries rejected.
        let too_many_path = root.join("too_many.zip");
        {
            let f = File::create(&too_many_path).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            for i in 0..=MAX_ZIP_ENTRIES {
                zw.start_file(format!("f{i}.txt"), opts).unwrap();
            }
            zw.finish().unwrap();
        }
        assert!(matches!(
            validate_zip_archive(&too_many_path),
            Err(SelfUpdateError::InvalidArchive(_))
        ));

        // SU-N8: Spoofed-header ZIP bomb whose declared uncompressed_size is patched down to 16
        // bytes while the real deflate stream decompresses to 256 KiB (> 64 KiB test cap).
        let payload = vec![0u8; 256 * 1024];
        let mut bomb = build_zip_bytes(&[("bomb.bin", &payload, CompressionMethod::Deflated)]);
        let real_len_le = (payload.len() as u32).to_le_bytes();
        let fake_len_le = 16u32.to_le_bytes();
        // Patch both local header and central directory uncompressed_size fields.
        let mut patched_count = 0usize;
        let mut i = 0usize;
        while i + 4 <= bomb.len() {
            if bomb[i..i + 4] == real_len_le {
                bomb[i..i + 4].copy_from_slice(&fake_len_le);
                patched_count += 1;
                i += 4;
            } else {
                i += 1;
            }
        }
        assert!(
            patched_count >= 2,
            "expected to spoof both local and central directory uncompressed sizes"
        );
        let bomb_path = root.join("spoofed_bomb.zip");
        fs::write(&bomb_path, &bomb).unwrap();
        assert!(
            matches!(
                validate_zip_archive_with_limit(&bomb_path, 64 * 1024),
                Err(SelfUpdateError::InvalidArchive(_))
            ),
            "spoofed-header deflate bomb must be rejected by actual-bytes cap"
        );

        let _ = fs::remove_dir_all(&root);
    }

    // --- 5. Executable magic validation ---

    #[test]
    fn executable_magic_validation_checks_windows_pe_and_macos_macho() {
        let root = unique_temp_dir("magic");

        let good_pe = root.join("good.exe");
        fs::write(&good_pe, make_valid_pe(b"ok")).unwrap();
        assert!(validate_pe_file(&good_pe).is_ok());

        // Bad PE cases: too small, wrong MZ, e_lfanew out of bounds, bad PE signature.
        let small = root.join("small.exe");
        fs::write(&small, b"MZ").unwrap();
        assert!(validate_pe_file(&small).is_err());

        let bad_mz = root.join("bad_mz.exe");
        let mut b = make_valid_pe(b"x");
        b[0] = b'X';
        fs::write(&bad_mz, &b).unwrap();
        assert!(validate_pe_file(&bad_mz).is_err());

        let bad_off = root.join("bad_off.exe");
        let mut b = make_valid_pe(b"x");
        b[0x3c..0x40].copy_from_slice(&99999u32.to_le_bytes());
        fs::write(&bad_off, &b).unwrap();
        assert!(validate_pe_file(&bad_off).is_err());

        let bad_pe_sig = root.join("bad_pe.exe");
        let mut b = make_valid_pe(b"x");
        b[0x40..0x44].copy_from_slice(b"NE\0\0");
        fs::write(&bad_pe_sig, &b).unwrap();
        assert!(validate_pe_file(&bad_pe_sig).is_err());

        // All 6 valid Mach-O magics accepted.
        for (i, magic) in [
            [0xCA, 0xFE, 0xBA, 0xBE],
            [0xBE, 0xBA, 0xFE, 0xCA],
            [0xFE, 0xED, 0xFA, 0xCF],
            [0xCF, 0xFA, 0xED, 0xFE],
            [0xFE, 0xED, 0xFA, 0xCE],
            [0xCE, 0xFA, 0xED, 0xFE],
        ]
        .iter()
        .enumerate()
        {
            let p = root.join(format!("macho_{i}"));
            fs::write(&p, make_valid_macho(*magic, b"bin")).unwrap();
            assert!(validate_macho_file(&p).is_ok());
        }

        // Invalid Mach-O rejected.
        let elf = root.join("elf");
        fs::write(&elf, b"\x7fELFxxxx").unwrap();
        assert!(validate_macho_file(&elf).is_err());
        assert!(validate_macho_file(&good_pe).is_err());

        let _ = fs::remove_dir_all(&root);
    }

    // --- 6. Capability pre-flight ---

    #[test]
    fn capability_preflight_covers_windows_macos_translocation_non_bundle_readonly_and_linux() {
        let root = unique_temp_dir("capability");
        let win_exe = root.join("NemBlitzCaller.exe");
        fs::write(&win_exe, make_valid_pe(b"cur")).unwrap();

        let rw_files = FaultFileOps::default();
        let ro_files = FaultFileOps {
            fail_probe: true,
            ..Default::default()
        };

        assert_eq!(
            check_install_capability_for(TargetPlatform::Windows, &win_exe, 100, &rw_files),
            InstallCapability::Supported
        );
        assert!(matches!(
            check_install_capability_for(TargetPlatform::Windows, &win_exe, 100, &ro_files),
            InstallCapability::ReadOnly(_)
        ));

        let mac_exe = root
            .join("My Blitz.app")
            .join("Contents")
            .join("MacOS")
            .join("NemBlitzCaller");
        assert_eq!(
            check_install_capability_for(TargetPlatform::MacOs, &mac_exe, 100, &rw_files),
            InstallCapability::Supported
        );
        assert!(matches!(
            check_install_capability_for(TargetPlatform::MacOs, &mac_exe, 100, &ro_files),
            InstallCapability::ReadOnly(_)
        ));

        let translocated = PathBuf::from(
            "/private/var/folders/xx/AppTranslocation/ABCD/d/Nem Blitz Caller.app/Contents/MacOS/NemBlitzCaller",
        );
        assert!(matches!(
            check_install_capability_for(TargetPlatform::MacOs, &translocated, 100, &rw_files),
            InstallCapability::Unsupported(_)
        ));

        let cargo_bin = PathBuf::from("/Users/dev/target/release/NemBlitzCaller");
        assert!(matches!(
            check_install_capability_for(TargetPlatform::MacOs, &cargo_bin, 100, &rw_files),
            InstallCapability::Unsupported(_)
        ));

        assert!(matches!(
            check_install_capability_for(TargetPlatform::Other, &win_exe, 100, &rw_files),
            InstallCapability::Unsupported(_)
        ));

        let _ = fs::remove_dir_all(&root);
    }

    // --- 7. Windows swap, renamed exe, retries, .old.<pid>, rollback & RollbackFailed ---

    #[test]
    fn windows_swap_renamed_exe_relaunch_args_and_retry_on_placement() {
        let root = unique_temp_dir("win_renamed");
        let app_dir = root.join("portable");
        let stage_dir = root
            .join("data")
            .join(UPDATE_STAGING_DIR_NAME)
            .join("pid-77-v1.0.0");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&stage_dir).unwrap();

        let old_pe = make_valid_pe(b"old-build");
        let new_pe = make_valid_pe(b"new-build");
        // Renamed executable on disk, while ZIP contains canonical NemBlitzCaller.exe.
        let renamed_exe = app_dir.join("BlitzCaller-Work.exe");
        fs::write(&renamed_exe, &old_pe).unwrap();

        let zip_bytes =
            build_zip_bytes(&[("NemBlitzCaller.exe", &new_pe, CompressionMethod::Deflated)]);
        let zip_path = stage_dir.join("NemBlitzCaller-v1.0.0-windows-x64.zip");
        fs::write(&zip_path, &zip_bytes).unwrap();

        let mut cfg = test_config(root.join("data"), &[]);
        cfg.relaunch_args = vec!["--data-dir".to_string(), r"C:\Work\Data".to_string()];

        let staged = StagedUpdate {
            version: "1.0.0".to_string(),
            sha256_hex: sha256_hex(&zip_bytes),
            zip_path,
            staging_dir: stage_dir.clone(),
            install_target: renamed_exe.clone(),
            companions_to_swap: Vec::new(),
        };

        let files = FaultFileOps::default();
        files.fail_transient("rename_from", "BlitzCaller-Work.exe", 2);
        files.fail_transient("rename_to", "BlitzCaller-Work.exe", 2);
        let launcher = FakeLauncher::default();
        let cwd = root.join("cwd");

        apply_staged_update_with(
            &cfg,
            TargetPlatform::Windows,
            &staged,
            77,
            Some(&cwd),
            instant_retry(10),
            &files,
            &RealExtractor,
            &launcher,
        )
        .unwrap();

        assert_eq!(fs::read(&renamed_exe).unwrap(), new_pe);
        assert_eq!(
            fs::read(app_dir.join("BlitzCaller-Work.exe.old")).unwrap(),
            old_pe
        );
        assert!(!stage_dir.exists());

        let calls = launcher.windows_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, renamed_exe);
        assert_eq!(calls[0].1, cfg.relaunch_args);
        assert_eq!(calls[0].2, Some(cwd));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn windows_swap_locked_stale_old_falls_back_to_old_pid() {
        let root = unique_temp_dir("win_old_pid");
        let app_dir = root.join("app");
        let stage_dir = root.join("stage");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&stage_dir).unwrap();

        let old_pe = make_valid_pe(b"v0.9");
        let new_pe = make_valid_pe(b"v1.0");
        let exe_path = app_dir.join("NemBlitzCaller.exe");
        fs::write(&exe_path, &old_pe).unwrap();
        fs::write(app_dir.join("NemBlitzCaller.exe.old"), b"locked-stale").unwrap();

        let zip_bytes =
            build_zip_bytes(&[("NemBlitzCaller.exe", &new_pe, CompressionMethod::Stored)]);
        let zip_path = stage_dir.join("update.zip");
        fs::write(&zip_path, &zip_bytes).unwrap();

        let cfg = test_config(root.join("data"), &[]);
        let staged = StagedUpdate {
            version: "1.0.0".to_string(),
            sha256_hex: sha256_hex(&zip_bytes),
            zip_path,
            staging_dir: stage_dir,
            install_target: exe_path.clone(),
            companions_to_swap: Vec::new(),
        };

        let files = FaultFileOps::default();
        files.fail_permanent("remove_file", "NemBlitzCaller.exe.old");
        let launcher = FakeLauncher::default();

        apply_staged_update_with(
            &cfg,
            TargetPlatform::Windows,
            &staged,
            888,
            None,
            instant_retry(3),
            &files,
            &RealExtractor,
            &launcher,
        )
        .unwrap();

        assert_eq!(fs::read(&exe_path).unwrap(), new_pe);
        assert_eq!(
            fs::read(app_dir.join("NemBlitzCaller.exe.old.888")).unwrap(),
            old_pe
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn windows_swap_rolls_back_on_placement_and_launch_failure_and_reports_rollback_failed() {
        let root = unique_temp_dir("win_rollback");
        let app_dir = root.join("app");
        let stage_dir = root.join("stage");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&stage_dir).unwrap();

        let old_pe = make_valid_pe(b"old-stable");
        let new_pe = make_valid_pe(b"new-broken");
        let exe_path = app_dir.join("NemBlitzCaller.exe");
        fs::write(&exe_path, &old_pe).unwrap();

        let zip_bytes =
            build_zip_bytes(&[("NemBlitzCaller.exe", &new_pe, CompressionMethod::Stored)]);
        let zip_path = stage_dir.join("update.zip");
        fs::write(&zip_path, &zip_bytes).unwrap();

        let cfg = test_config(root.join("data"), &[]);
        let staged = StagedUpdate {
            version: "1.0.0".to_string(),
            sha256_hex: sha256_hex(&zip_bytes),
            zip_path,
            staging_dir: stage_dir,
            install_target: exe_path.clone(),
            companions_to_swap: Vec::new(),
        };

        // (a) Placement fails -> rollback succeeds even with transient PermissionDenied on restore!
        let files_place = FaultFileOps::default();
        files_place.fail_permanent("rename_from", "NemBlitzCaller.exe.new.101");
        files_place.fail_transient("rename_from", "NemBlitzCaller.exe.old", 2);
        let err = apply_staged_update_with(
            &cfg,
            TargetPlatform::Windows,
            &staged,
            101,
            None,
            instant_retry(5),
            &files_place,
            &RealExtractor,
            &FakeLauncher::default(),
        )
        .unwrap_err();
        assert!(matches!(err, SelfUpdateError::SwapFailed(_)));
        assert_eq!(fs::read(&exe_path).unwrap(), old_pe);
        assert!(!app_dir.join("NemBlitzCaller.exe.new.101").exists());

        // (b) Launch fails -> removes placed new exe & restores backup with transient retry.
        let files_launch = FaultFileOps::default();
        files_launch.fail_transient("rename_from", "NemBlitzCaller.exe.old", 2);
        let fail_launcher = FakeLauncher {
            fail_launch: true,
            ..Default::default()
        };
        let err2 = apply_staged_update_with(
            &cfg,
            TargetPlatform::Windows,
            &staged,
            102,
            None,
            instant_retry(5),
            &files_launch,
            &RealExtractor,
            &fail_launcher,
        )
        .unwrap_err();
        assert!(matches!(err2, SelfUpdateError::LaunchFailed(_)));
        assert_eq!(fs::read(&exe_path).unwrap(), old_pe);

        // (c) Launch fails AND rollback rename permanently blocked -> RollbackFailed with exact paths.
        let files_rb_fail = FaultFileOps::default();
        files_rb_fail.fail_permanent("rename_from", "NemBlitzCaller.exe.old");
        let err3 = apply_staged_update_with(
            &cfg,
            TargetPlatform::Windows,
            &staged,
            103,
            None,
            instant_retry(3),
            &files_rb_fail,
            &RealExtractor,
            &fail_launcher,
        )
        .unwrap_err();
        match &err3 {
            SelfUpdateError::RollbackFailed {
                backup_path,
                target_path,
                ..
            } => {
                assert_eq!(backup_path, &app_dir.join("NemBlitzCaller.exe.old"));
                assert_eq!(target_path, &exe_path);
            }
            other => panic!("expected RollbackFailed, got {other:?}"),
        }
        let msg = err3.user_message();
        assert!(msg.contains("NemBlitzCaller.exe.old"));
        assert!(msg.contains("NemBlitzCaller.exe"));
        assert!(msg.contains("reinstall from the latest release"));
        assert!(!msg.to_ascii_lowercase().contains("github"));

        let _ = fs::remove_dir_all(&root);
    }

    // --- 8. Windows companion binaries full matrix (SU-F2) ---

    #[test]
    fn windows_companion_exes_full_matrix_present_absent_missing_and_two_binary_rollback() {
        let root = unique_temp_dir("win_companion");
        let companions: &'static [&'static str] = &["simcoach.exe"];

        let old_gui = make_valid_pe(b"gui-v1");
        let new_gui = make_valid_pe(b"gui-v2");
        let old_cli = make_valid_pe(b"cli-v1");
        let new_cli = make_valid_pe(b"cli-v2");

        let both_zip = build_zip_bytes(&[
            ("NemSimCoach.exe", &new_gui, CompressionMethod::Stored),
            ("simcoach.exe", &new_cli, CompressionMethod::Stored),
        ]);
        let gui_only_zip =
            build_zip_bytes(&[("NemSimCoach.exe", &new_gui, CompressionMethod::Stored)]);

        let sim_cfg = |data_dir: PathBuf| SelfUpdateConfig {
            repo_name: "Nem-Sim-Coach",
            app_display_name: "Nem Sim Coach",
            windows_zip_pattern: "Nem-Sim-Coach-v{version}-windows-x64.zip",
            macos_zip_pattern: "Nem-Sim-Coach-v{version}-macos-universal.zip",
            windows_primary_exe: "NemSimCoach.exe",
            windows_companion_exes: companions,
            macos_app_bundle: "Nem Sim Coach.app",
            macos_primary_exe: "NemSimCoach",
            data_dir,
            user_agent: "Nem-Sim-Coach/0.7.4".to_string(),
            relaunch_args: Vec::new(),
        };

        // (a) Companion present on disk AND in ZIP -> lockstep swap of both binaries.
        {
            let dir = root.join("present");
            let stage = root.join("stage_present");
            fs::create_dir_all(&dir).unwrap();
            fs::create_dir_all(&stage).unwrap();
            let gui = dir.join("NemSimCoach.exe");
            let cli = dir.join("simcoach.exe");
            fs::write(&gui, &old_gui).unwrap();
            fs::write(&cli, &old_cli).unwrap();
            let zp = stage.join("sim.zip");
            fs::write(&zp, &both_zip).unwrap();

            let staged = StagedUpdate {
                version: "0.8.0".to_string(),
                sha256_hex: sha256_hex(&both_zip),
                zip_path: zp,
                staging_dir: stage,
                install_target: gui.clone(),
                companions_to_swap: vec!["simcoach.exe".to_string()],
            };
            apply_staged_update_with(
                &sim_cfg(root.join("d1")),
                TargetPlatform::Windows,
                &staged,
                201,
                None,
                instant_retry(3),
                &RealFileOps,
                &RealExtractor,
                &FakeLauncher::default(),
            )
            .unwrap();
            assert_eq!(fs::read(&gui).unwrap(), new_gui);
            assert_eq!(fs::read(&cli).unwrap(), new_cli);
            assert_eq!(fs::read(dir.join("NemSimCoach.exe.old")).unwrap(), old_gui);
            assert_eq!(fs::read(dir.join("simcoach.exe.old")).unwrap(), old_cli);
        }

        // (b) Companion absent on disk -> skipped cleanly, primary swaps alone.
        {
            let dir = root.join("absent");
            let stage = root.join("stage_absent");
            fs::create_dir_all(&dir).unwrap();
            fs::create_dir_all(&stage).unwrap();
            let gui = dir.join("NemSimCoach.exe");
            fs::write(&gui, &old_gui).unwrap();
            let zp = stage.join("sim.zip");
            fs::write(&zp, &gui_only_zip).unwrap();

            let staged = StagedUpdate {
                version: "0.8.0".to_string(),
                sha256_hex: sha256_hex(&gui_only_zip),
                zip_path: zp,
                staging_dir: stage,
                install_target: gui.clone(),
                companions_to_swap: Vec::new(),
            };
            apply_staged_update_with(
                &sim_cfg(root.join("d2")),
                TargetPlatform::Windows,
                &staged,
                202,
                None,
                instant_retry(3),
                &RealFileOps,
                &RealExtractor,
                &FakeLauncher::default(),
            )
            .unwrap();
            assert_eq!(fs::read(&gui).unwrap(), new_gui);
            assert!(!dir.join("simcoach.exe").exists());
        }

        // (c) Companion present on disk but MISSING from ZIP -> fail closed BEFORE any mutation.
        {
            let dir = root.join("missing_in_zip");
            let stage = root.join("stage_missing");
            fs::create_dir_all(&dir).unwrap();
            fs::create_dir_all(&stage).unwrap();
            let gui = dir.join("NemSimCoach.exe");
            let cli = dir.join("simcoach.exe");
            fs::write(&gui, &old_gui).unwrap();
            fs::write(&cli, &old_cli).unwrap();
            let zp = stage.join("sim.zip");
            fs::write(&zp, &gui_only_zip).unwrap();

            let staged = StagedUpdate {
                version: "0.8.0".to_string(),
                sha256_hex: sha256_hex(&gui_only_zip),
                zip_path: zp,
                staging_dir: stage,
                install_target: gui.clone(),
                companions_to_swap: Vec::new(),
            };
            let err = apply_staged_update_with(
                &sim_cfg(root.join("d3")),
                TargetPlatform::Windows,
                &staged,
                203,
                None,
                instant_retry(3),
                &RealFileOps,
                &RealExtractor,
                &FakeLauncher::default(),
            )
            .unwrap_err();
            assert_eq!(
                err,
                SelfUpdateError::MissingCompanionInArchive("simcoach.exe".to_string())
            );
            assert_eq!(fs::read(&gui).unwrap(), old_gui);
            assert_eq!(fs::read(&cli).unwrap(), old_cli);
            assert!(!dir.join("NemSimCoach.exe.old").exists());
            assert!(!dir.join("simcoach.exe.old").exists());
        }

        // (d) Companion placement failure -> BOTH primary and companion rolled back intact.
        {
            let dir = root.join("rb_place");
            let stage = root.join("stage_rb_place");
            fs::create_dir_all(&dir).unwrap();
            fs::create_dir_all(&stage).unwrap();
            let gui = dir.join("NemSimCoach.exe");
            let cli = dir.join("simcoach.exe");
            fs::write(&gui, &old_gui).unwrap();
            fs::write(&cli, &old_cli).unwrap();
            let zp = stage.join("sim.zip");
            fs::write(&zp, &both_zip).unwrap();

            let staged = StagedUpdate {
                version: "0.8.0".to_string(),
                sha256_hex: sha256_hex(&both_zip),
                zip_path: zp,
                staging_dir: stage,
                install_target: gui.clone(),
                companions_to_swap: vec!["simcoach.exe".to_string()],
            };
            let files = FaultFileOps::default();
            files.fail_permanent("rename_from", "simcoach.exe.new.204");
            let err = apply_staged_update_with(
                &sim_cfg(root.join("d4")),
                TargetPlatform::Windows,
                &staged,
                204,
                None,
                instant_retry(3),
                &files,
                &RealExtractor,
                &FakeLauncher::default(),
            )
            .unwrap_err();
            assert!(matches!(err, SelfUpdateError::SwapFailed(_)));
            assert_eq!(fs::read(&gui).unwrap(), old_gui);
            assert_eq!(fs::read(&cli).unwrap(), old_cli);
        }

        // (e) Launch failure -> BOTH primary and companion rolled back intact.
        {
            let dir = root.join("rb_launch");
            let stage = root.join("stage_rb_launch");
            fs::create_dir_all(&dir).unwrap();
            fs::create_dir_all(&stage).unwrap();
            let gui = dir.join("NemSimCoach.exe");
            let cli = dir.join("simcoach.exe");
            fs::write(&gui, &old_gui).unwrap();
            fs::write(&cli, &old_cli).unwrap();
            let zp = stage.join("sim.zip");
            fs::write(&zp, &both_zip).unwrap();

            let staged = StagedUpdate {
                version: "0.8.0".to_string(),
                sha256_hex: sha256_hex(&both_zip),
                zip_path: zp,
                staging_dir: stage,
                install_target: gui.clone(),
                companions_to_swap: vec!["simcoach.exe".to_string()],
            };
            let err = apply_staged_update_with(
                &sim_cfg(root.join("d5")),
                TargetPlatform::Windows,
                &staged,
                205,
                None,
                instant_retry(3),
                &RealFileOps,
                &RealExtractor,
                &FakeLauncher {
                    fail_launch: true,
                    ..Default::default()
                },
            )
            .unwrap_err();
            assert!(matches!(err, SelfUpdateError::LaunchFailed(_)));
            assert_eq!(fs::read(&gui).unwrap(), old_gui);
            assert_eq!(fs::read(&cli).unwrap(), old_cli);
        }

        let _ = fs::remove_dir_all(&root);
    }

    // --- 9. macOS .app bundle swap, same-volume staging, stale .old & rollback ---

    #[test]
    fn macos_bundle_swap_same_volume_stage_renamed_bundle_stale_old_relaunch_and_rollback() {
        let root = unique_temp_dir("macos_swap");
        let apps_dir = root.join("Applications");
        let stage_zip_dir = root
            .join("data")
            .join(UPDATE_STAGING_DIR_NAME)
            .join("pid-301-v1.0.0");
        let bundle_path = apps_dir.join("My Blitz.app");
        let old_exe_path = bundle_path
            .join("Contents")
            .join("MacOS")
            .join("NemBlitzCaller");
        fs::create_dir_all(old_exe_path.parent().unwrap()).unwrap();
        fs::create_dir_all(&stage_zip_dir).unwrap();

        let old_macho = make_valid_macho([0xCA, 0xFE, 0xBA, 0xBE], b"old-mac");
        let new_macho = make_valid_macho([0xCF, 0xFA, 0xED, 0xFE], b"new-mac");
        fs::write(&old_exe_path, &old_macho).unwrap();

        // Stale non-empty .old bundle directory present before swap.
        let stale_old = apps_dir.join("My Blitz.app.old");
        fs::create_dir_all(stale_old.join("Contents")).unwrap();
        fs::write(stale_old.join("Contents").join("Info.plist"), b"stale").unwrap();

        let zip_bytes = build_zip_bytes(&[(
            "Nem Blitz Caller.app/Contents/MacOS/NemBlitzCaller",
            &new_macho,
            CompressionMethod::Stored,
        )]);
        let zip_path = stage_zip_dir.join("NemBlitzCaller-v1.0.0-macOS-Universal.zip");
        fs::write(&zip_path, &zip_bytes).unwrap();

        let mut cfg = test_config(root.join("data"), &[]);
        cfg.relaunch_args = vec!["--root".to_string(), "/Users/me/SimRoot".to_string()];

        let resolved = resolve_macos_bundle(&old_exe_path).unwrap();
        assert_eq!(resolved.bundle_parent, apps_dir);
        assert_eq!(resolved.actual_bundle_name, "My Blitz.app");

        let staged = StagedUpdate {
            version: "1.0.0".to_string(),
            sha256_hex: sha256_hex(&zip_bytes),
            zip_path: zip_path.clone(),
            staging_dir: stage_zip_dir.clone(),
            install_target: bundle_path.clone(),
            companions_to_swap: Vec::new(),
        };

        let extractor = FakeExtractor {
            recorded_stage_dirs: Mutex::new(Vec::new()),
            bundle_name: "Nem Blitz Caller.app".to_string(),
            exe_name: "NemBlitzCaller".to_string(),
            macho_bytes: new_macho.clone(),
            fail: false,
        };
        let launcher = FakeLauncher::default();

        // (a) Happy path: same-volume staging inside Applications/, stale .old removed, full path passed to open -n.
        apply_staged_update_with(
            &cfg,
            TargetPlatform::MacOs,
            &staged,
            301,
            None,
            instant_retry(3),
            &RealFileOps,
            &extractor,
            &launcher,
        )
        .unwrap();

        {
            let stage_dirs = extractor.recorded_stage_dirs.lock().unwrap();
            assert_eq!(stage_dirs.len(), 1);
            assert_eq!(stage_dirs[0], apps_dir.join(".My Blitz.app.stage.301"));
            assert!(
                !stage_dirs[0].exists(),
                "stage dir must be cleaned on success"
            );
        }
        assert_eq!(fs::read(&old_exe_path).unwrap(), new_macho);
        assert_eq!(
            fs::read(
                apps_dir
                    .join("My Blitz.app.old")
                    .join("Contents")
                    .join("MacOS")
                    .join("NemBlitzCaller")
            )
            .unwrap(),
            old_macho
        );
        {
            let mac_calls = launcher.macos_calls.lock().unwrap();
            assert_eq!(mac_calls.len(), 1);
            assert_eq!(mac_calls[0].0, bundle_path);
            assert_eq!(mac_calls[0].1, cfg.relaunch_args);
        }

        // (b) Locked stale .old dir falls back to .old.<pid> AND open -n failure rolls back cleanly.
        fs::create_dir_all(&stage_zip_dir).unwrap();
        fs::write(&zip_path, &zip_bytes).unwrap();
        let files = FaultFileOps::default();
        files.fail_permanent("remove_dir_all", "My Blitz.app.old");
        let fail_launcher = FakeLauncher {
            fail_launch: true,
            ..Default::default()
        };
        let err = apply_staged_update_with(
            &cfg,
            TargetPlatform::MacOs,
            &staged,
            302,
            None,
            instant_retry(3),
            &files,
            &extractor,
            &fail_launcher,
        )
        .unwrap_err();
        assert!(matches!(err, SelfUpdateError::LaunchFailed(_)));
        assert_eq!(fs::read(&old_exe_path).unwrap(), new_macho);
        assert!(
            !apps_dir.join(".My Blitz.app.stage.302").exists(),
            "stage dir must be cleaned on failure"
        );

        let _ = fs::remove_dir_all(&root);
    }

    // --- 10. Exact-name startup cleanup (SU-F1 & SU-N7) ---

    #[test]
    fn exact_name_startup_cleanup_preserves_unrelated_files_and_respects_settle_delay() {
        let root = unique_temp_dir("cleanup");
        let data_dir = root.join("data");
        let win_dir = root.join("win_downloads");
        fs::create_dir_all(&win_dir).unwrap();

        let exe_path = win_dir.join("Blitz-Work.exe");
        fs::write(&exe_path, b"active-exe").unwrap();

        // Owned Windows artifacts (must be removed).
        let owned_win = [
            "Blitz-Work.exe.old",
            "Blitz-Work.exe.old.42",
            "Blitz-Work.exe.new.42",
            "simcoach.exe.old",
            "simcoach.exe.old.77",
            "simcoach.exe.new.77",
            ".nem-update-write-probe.99",
        ];
        for name in owned_win {
            fs::write(win_dir.join(name), b"owned").unwrap();
        }

        // Unrelated user files in Downloads/Desktop (MUST survive untouched!).
        let unrelated_win = [
            "notes.old",
            "x.new.1",
            "other.exe.old.99",
            "my-app.old",
            "Blitz-Work.exe.old.bak",
            "simcoach.exe",
        ];
        for name in unrelated_win {
            fs::write(win_dir.join(name), b"user-file").unwrap();
        }

        // Staging dirs: other PID removed, current PID preserved.
        let staging_root = data_dir.join(UPDATE_STAGING_DIR_NAME);
        let other_pid_dir = staging_root.join("pid-111-v0.9.3");
        let same_pid_dir = staging_root.join("pid-999-v0.9.4");
        fs::create_dir_all(&other_pid_dir).unwrap();
        fs::create_dir_all(&same_pid_dir).unwrap();
        fs::write(other_pid_dir.join("stale.zip"), b"stale").unwrap();
        fs::write(same_pid_dir.join("mine.zip"), b"mine").unwrap();

        let cfg = test_config(data_dir.clone(), &["simcoach.exe"]);
        let start = Instant::now();
        run_startup_cleanup_with(
            &cfg,
            TargetPlatform::Windows,
            &exe_path,
            999,
            RetryPolicy {
                max_attempts: 3,
                base_delay: Duration::ZERO,
                max_delay: Duration::ZERO,
                cleanup_settle_delay: Duration::from_millis(30),
            },
            &RealFileOps,
        );
        assert!(
            start.elapsed() >= Duration::from_millis(25),
            "startup cleanup must honor cleanup_settle_delay"
        );

        assert!(exe_path.exists());
        for name in owned_win {
            assert!(
                !win_dir.join(name).exists(),
                "owned {name} should be removed"
            );
        }
        for name in unrelated_win {
            assert!(
                win_dir.join(name).exists(),
                "unrelated user file {name} must survive cleanup"
            );
        }
        assert!(!other_pid_dir.exists());
        assert!(same_pid_dir.exists());

        // When current PID staging dir is removed and cleanup runs, empty update-staging/ is removed.
        fs::remove_dir_all(&same_pid_dir).unwrap();
        run_startup_cleanup_with(
            &cfg,
            TargetPlatform::Windows,
            &exe_path,
            999,
            instant_retry(3),
            &RealFileOps,
        );
        assert!(!staging_root.exists());

        // macOS exact-name cleanup.
        let mac_parent = root.join("mac_apps");
        let mac_exe = mac_parent
            .join("My App.app")
            .join("Contents")
            .join("MacOS")
            .join("NemBlitzCaller");
        fs::create_dir_all(mac_exe.parent().unwrap()).unwrap();
        fs::write(&mac_exe, b"active-mac").unwrap();

        for owned_dir in [
            "My App.app.old",
            "My App.app.old.42",
            ".My App.app.stage.55",
        ] {
            fs::create_dir_all(mac_parent.join(owned_dir)).unwrap();
            fs::write(mac_parent.join(owned_dir).join("file"), b"x").unwrap();
        }
        fs::write(mac_parent.join(".nem-update-write-probe.99"), b"p").unwrap();
        fs::create_dir_all(mac_parent.join("other.app.old")).unwrap();
        fs::write(mac_parent.join("notes.old"), b"keep").unwrap();
        fs::write(mac_parent.join("my-app.old"), b"keep").unwrap();

        run_startup_cleanup_with(
            &cfg,
            TargetPlatform::MacOs,
            &mac_exe,
            999,
            instant_retry(3),
            &RealFileOps,
        );
        assert!(mac_exe.exists());
        assert!(!mac_parent.join("My App.app.old").exists());
        assert!(!mac_parent.join("My App.app.old.42").exists());
        assert!(!mac_parent.join(".My App.app.stage.55").exists());
        assert!(!mac_parent.join(".nem-update-write-probe.99").exists());
        assert!(mac_parent.join("other.app.old").exists());
        assert!(mac_parent.join("notes.old").exists());
        assert!(mac_parent.join("my-app.old").exists());

        let _ = fs::remove_dir_all(&root);
    }

    // --- 11. F1: primary-first rollback + collect ALL unrestored backup/target pairs ---

    #[test]
    fn windows_rollback_restores_primary_even_when_companion_restore_fails_and_collects_all_failures()
     {
        let root = unique_temp_dir("f1_rollback_all");
        let companions: &'static [&'static str] = &["simcoach.exe"];

        let old_gui = make_valid_pe(b"gui-v1");
        let new_gui = make_valid_pe(b"gui-v2");
        let old_cli = make_valid_pe(b"cli-v1");
        let new_cli = make_valid_pe(b"cli-v2");

        let both_zip = build_zip_bytes(&[
            ("NemSimCoach.exe", &new_gui, CompressionMethod::Stored),
            ("simcoach.exe", &new_cli, CompressionMethod::Stored),
        ]);
        let zip_hash = sha256_hex(&both_zip);

        let sim_cfg = |data_dir: PathBuf| SelfUpdateConfig {
            repo_name: "Nem-Sim-Coach",
            app_display_name: "Nem Sim Coach",
            windows_zip_pattern: "Nem-Sim-Coach-v{version}-windows-x64.zip",
            macos_zip_pattern: "Nem-Sim-Coach-v{version}-macos-universal.zip",
            windows_primary_exe: "NemSimCoach.exe",
            windows_companion_exes: companions,
            macos_app_bundle: "Nem Sim Coach.app",
            macos_primary_exe: "NemSimCoach",
            data_dir,
            user_agent: "Nem-Sim-Coach/0.7.4".to_string(),
            relaunch_args: Vec::new(),
        };

        // (a) Block ONLY companion restore -> primary MUST still be restored and companion reported.
        {
            let dir = root.join("comp_only_blocked");
            let stage = root.join("stage_a");
            fs::create_dir_all(&dir).unwrap();
            fs::create_dir_all(&stage).unwrap();
            let gui = dir.join("NemSimCoach.exe");
            let cli = dir.join("simcoach.exe");
            fs::write(&gui, &old_gui).unwrap();
            fs::write(&cli, &old_cli).unwrap();
            let zp = stage.join("sim.zip");
            fs::write(&zp, &both_zip).unwrap();

            let staged = StagedUpdate {
                version: "0.8.0".to_string(),
                sha256_hex: zip_hash.clone(),
                zip_path: zp,
                staging_dir: stage,
                install_target: gui.clone(),
                companions_to_swap: vec!["simcoach.exe".to_string()],
            };

            let files = FaultFileOps::default();
            files.fail_permanent("rename_from", "simcoach.exe.old");
            let err = apply_staged_update_with(
                &sim_cfg(root.join("da")),
                TargetPlatform::Windows,
                &staged,
                401,
                None,
                instant_retry(3),
                &files,
                &RealExtractor,
                &FakeLauncher {
                    fail_launch: true,
                    ..Default::default()
                },
            )
            .unwrap_err();

            assert!(!err.is_retryable());
            assert_eq!(
                fs::read(&gui).unwrap(),
                old_gui,
                "primary executable MUST be restored even when companion restore is blocked"
            );
            assert!(
                dir.join("simcoach.exe.old").exists(),
                "unrestored companion backup must remain on disk"
            );
            match &err {
                SelfUpdateError::RollbackFailed {
                    backup_path,
                    target_path,
                    additional_failures,
                    ..
                } => {
                    assert_eq!(backup_path, &dir.join("simcoach.exe.old"));
                    assert_eq!(target_path, &cli);
                    assert!(additional_failures.is_empty());
                }
                other => panic!("expected RollbackFailed, got {other:?}"),
            }
            let msg = err.user_message();
            assert!(msg.contains("simcoach.exe.old"));
            assert!(msg.contains("simcoach.exe"));
        }

        // (b) Block BOTH primary and companion restores -> BOTH unrestored pairs reported!
        {
            let dir = root.join("both_blocked");
            let stage = root.join("stage_b");
            fs::create_dir_all(&dir).unwrap();
            fs::create_dir_all(&stage).unwrap();
            let gui = dir.join("NemSimCoach.exe");
            let cli = dir.join("simcoach.exe");
            fs::write(&gui, &old_gui).unwrap();
            fs::write(&cli, &old_cli).unwrap();
            let zp = stage.join("sim.zip");
            fs::write(&zp, &both_zip).unwrap();

            let staged = StagedUpdate {
                version: "0.8.0".to_string(),
                sha256_hex: zip_hash,
                zip_path: zp,
                staging_dir: stage,
                install_target: gui.clone(),
                companions_to_swap: vec!["simcoach.exe".to_string()],
            };

            let files = FaultFileOps::default();
            files.fail_permanent("rename_from", "NemSimCoach.exe.old");
            files.fail_permanent("rename_from", "simcoach.exe.old");
            let err = apply_staged_update_with(
                &sim_cfg(root.join("db")),
                TargetPlatform::Windows,
                &staged,
                402,
                None,
                instant_retry(3),
                &files,
                &RealExtractor,
                &FakeLauncher {
                    fail_launch: true,
                    ..Default::default()
                },
            )
            .unwrap_err();

            assert!(!err.is_retryable());
            match &err {
                SelfUpdateError::RollbackFailed {
                    backup_path,
                    target_path,
                    additional_failures,
                    ..
                } => {
                    assert_eq!(backup_path, &dir.join("NemSimCoach.exe.old"));
                    assert_eq!(target_path, &gui);
                    assert_eq!(additional_failures.len(), 1);
                    assert_eq!(
                        additional_failures[0].backup_path,
                        dir.join("simcoach.exe.old")
                    );
                    assert_eq!(additional_failures[0].target_path, cli);
                }
                other => panic!("expected RollbackFailed with both pairs, got {other:?}"),
            }
            let msg = err.user_message();
            assert!(msg.contains("NemSimCoach.exe.old"));
            assert!(msg.contains("NemSimCoach.exe"));
            assert!(msg.contains("simcoach.exe.old"));
            assert!(msg.contains("simcoach.exe"));
        }

        let _ = fs::remove_dir_all(&root);
    }

    // --- 12. F2: .old backup preservation on retry and startup cleanup (Windows & macOS) ---

    #[test]
    fn rollback_failed_preserves_backups_across_retry_and_startup_cleanup_on_windows_and_macos() {
        let root = unique_temp_dir("f2_preserve_old");

        // --- Windows ---
        let win_dir = root.join("win_app");
        let win_stage = root.join("win_stage");
        fs::create_dir_all(&win_dir).unwrap();
        fs::create_dir_all(&win_stage).unwrap();

        let old_pe = make_valid_pe(b"win-old");
        let new_pe = make_valid_pe(b"win-new");
        let win_exe = win_dir.join("NemBlitzCaller.exe");
        let win_old = win_dir.join("NemBlitzCaller.exe.old");
        let win_old_pid = win_dir.join("NemBlitzCaller.exe.old.55");
        let win_new_tmp = win_dir.join("NemBlitzCaller.exe.new.55");
        // Live exe is MISSING (post-RollbackFailed state); only .old backups exist.
        fs::write(&win_old, &old_pe).unwrap();
        fs::write(&win_old_pid, &old_pe).unwrap();
        fs::write(&win_new_tmp, &new_pe).unwrap();

        let win_zip =
            build_zip_bytes(&[("NemBlitzCaller.exe", &new_pe, CompressionMethod::Stored)]);
        let win_zip_path = win_stage.join("NemBlitzCaller-v1.0.0-windows-x64.zip");
        fs::write(&win_zip_path, &win_zip).unwrap();
        let win_cfg = test_config(root.join("win_data"), &["simcoach.exe"]);
        let win_staged = StagedUpdate {
            version: "1.0.0".to_string(),
            sha256_hex: sha256_hex(&win_zip),
            zip_path: win_zip_path.clone(),
            staging_dir: win_stage.clone(),
            install_target: win_exe.clone(),
            companions_to_swap: Vec::new(),
        };

        // 1. Windows startup cleanup MUST skip .old / .old.<pid> when live target is missing,
        //    while still cleaning .new.<pid> temp files.
        run_startup_cleanup_with(
            &win_cfg,
            TargetPlatform::Windows,
            &win_exe,
            999,
            instant_retry(3),
            &RealFileOps,
        );
        assert!(
            win_old.exists(),
            "startup cleanup must NEVER delete primary .old when live exe is missing"
        );
        assert!(
            win_old_pid.exists(),
            "startup cleanup must NEVER delete primary .old.<pid> when live exe is missing"
        );
        assert!(!win_new_tmp.exists(), "temp .new.<pid> should be cleaned");

        // 2. Windows retry while restore is still blocked MUST return RollbackFailed and NEVER delete .old.
        let blocked_win = FaultFileOps::default();
        blocked_win.fail_permanent("rename_from", "NemBlitzCaller.exe.old");
        blocked_win.fail_permanent("rename_from", "NemBlitzCaller.exe.old.55");
        let err = apply_staged_update_with(
            &win_cfg,
            TargetPlatform::Windows,
            &win_staged,
            501,
            None,
            instant_retry(3),
            &blocked_win,
            &RealExtractor,
            &FakeLauncher::default(),
        )
        .unwrap_err();
        assert!(matches!(err, SelfUpdateError::RollbackFailed { .. }));
        assert!(!err.is_retryable());
        assert!(!err.user_message().contains("intact"));
        assert!(
            win_old.exists(),
            "retry after RollbackFailed must NEVER delete the only remaining .old backup"
        );

        // 3. Windows retry once lock clears restores .old first and completes swap cleanly.
        let _ = fs::remove_file(&win_old_pid);
        apply_staged_update_with(
            &win_cfg,
            TargetPlatform::Windows,
            &win_staged,
            502,
            None,
            instant_retry(3),
            &RealFileOps,
            &RealExtractor,
            &FakeLauncher::default(),
        )
        .unwrap();
        assert_eq!(fs::read(&win_exe).unwrap(), new_pe);
        assert_eq!(fs::read(&win_old).unwrap(), old_pe);

        // 4. Windows companion cleanup safety: live primary exists, live companion is missing ->
        //    primary .old IS cleaned, companion .old SURVIVES!
        let comp_old = win_dir.join("simcoach.exe.old");
        fs::write(&comp_old, make_valid_pe(b"cli-old")).unwrap();
        run_startup_cleanup_with(
            &win_cfg,
            TargetPlatform::Windows,
            &win_exe,
            999,
            instant_retry(3),
            &RealFileOps,
        );
        assert!(
            !win_old.exists(),
            "primary .old cleaned once live exe exists"
        );
        assert!(
            comp_old.exists(),
            "companion .old MUST survive cleanup while live simcoach.exe is missing"
        );

        // --- macOS ---
        let mac_apps = root.join("mac_apps");
        let mac_stage_zip = root.join("mac_stage");
        fs::create_dir_all(&mac_apps).unwrap();
        fs::create_dir_all(&mac_stage_zip).unwrap();

        let old_macho = make_valid_macho([0xCA, 0xFE, 0xBA, 0xBE], b"mac-old");
        let new_macho = make_valid_macho([0xCF, 0xFA, 0xED, 0xFE], b"mac-new");
        let bundle_path = mac_apps.join("My Blitz.app");
        let mac_exe_path = bundle_path
            .join("Contents")
            .join("MacOS")
            .join("NemBlitzCaller");
        // Live My Blitz.app is MISSING (post-RollbackFailed state); only .old + .old.77 exist.
        let mac_old = mac_apps.join("My Blitz.app.old");
        let mac_old_pid = mac_apps.join("My Blitz.app.old.77");
        let mac_stage_leftover = mac_apps.join(".My Blitz.app.stage.77");
        for b in [&mac_old, &mac_old_pid] {
            let mdir = b.join("Contents").join("MacOS");
            fs::create_dir_all(&mdir).unwrap();
            fs::write(mdir.join("NemBlitzCaller"), &old_macho).unwrap();
        }
        fs::create_dir_all(&mac_stage_leftover).unwrap();

        let mac_cfg = test_config(root.join("mac_data"), &[]);
        // 5. macOS startup cleanup preserves .old and .old.<pid> when live .app is missing, cleans .stage.<pid>.
        run_startup_cleanup_with(
            &mac_cfg,
            TargetPlatform::MacOs,
            &mac_exe_path,
            999,
            instant_retry(3),
            &RealFileOps,
        );
        assert!(
            mac_old.exists(),
            "macOS startup cleanup must NEVER delete .app.old when live .app is missing"
        );
        assert!(
            mac_old_pid.exists(),
            "macOS startup cleanup must NEVER delete .app.old.<pid> when live .app is missing"
        );
        assert!(
            !mac_stage_leftover.exists(),
            "macOS leftover .stage.<pid> should be cleaned"
        );

        let mac_zip = build_zip_bytes(&[(
            "Nem Blitz Caller.app/Contents/MacOS/NemBlitzCaller",
            &new_macho,
            CompressionMethod::Stored,
        )]);
        let mac_zip_path = mac_stage_zip.join("NemBlitzCaller-v1.0.0-macOS-Universal.zip");
        fs::write(&mac_zip_path, &mac_zip).unwrap();
        let mac_staged = StagedUpdate {
            version: "1.0.0".to_string(),
            sha256_hex: sha256_hex(&mac_zip),
            zip_path: mac_zip_path,
            staging_dir: mac_stage_zip,
            install_target: bundle_path.clone(),
            companions_to_swap: Vec::new(),
        };
        let extractor = FakeExtractor {
            recorded_stage_dirs: Mutex::new(Vec::new()),
            bundle_name: "Nem Blitz Caller.app".to_string(),
            exe_name: "NemBlitzCaller".to_string(),
            macho_bytes: new_macho.clone(),
            fail: false,
        };

        // 6. macOS retry while restore is blocked returns RollbackFailed and preserves .app.old.
        let blocked_mac = FaultFileOps::default();
        blocked_mac.fail_permanent("rename_from", "My Blitz.app.old");
        blocked_mac.fail_permanent("rename_from", "My Blitz.app.old.77");
        let err_mac = apply_staged_update_with(
            &mac_cfg,
            TargetPlatform::MacOs,
            &mac_staged,
            503,
            None,
            instant_retry(3),
            &blocked_mac,
            &extractor,
            &FakeLauncher::default(),
        )
        .unwrap_err();
        assert!(matches!(err_mac, SelfUpdateError::RollbackFailed { .. }));
        assert!(!err_mac.is_retryable());
        assert!(
            mac_old.exists(),
            "macOS retry after RollbackFailed must NEVER delete .app.old"
        );

        // 7. macOS retry once lock clears restores .app.old first and completes swap cleanly.
        let _ = fs::remove_dir_all(&mac_old_pid);
        apply_staged_update_with(
            &mac_cfg,
            TargetPlatform::MacOs,
            &mac_staged,
            504,
            None,
            instant_retry(3),
            &RealFileOps,
            &extractor,
            &FakeLauncher::default(),
        )
        .unwrap();
        assert_eq!(fs::read(&mac_exe_path).unwrap(), new_macho);
        assert_eq!(
            fs::read(
                mac_old
                    .join("Contents")
                    .join("MacOS")
                    .join("NemBlitzCaller")
            )
            .unwrap(),
            old_macho
        );

        let _ = fs::remove_dir_all(&root);
    }

    // --- 13. F4: honest-header >128 MiB ZIP archive triggers actual-bytes cap error ---

    #[test]
    fn zip_safety_validator_rejects_honest_header_archive_over_128_mib() {
        let root = unique_temp_dir("f4_honest_129mib");
        let zip_path = root.join("honest_over_128mib.zip");
        {
            let f = File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .compression_level(Some(1));
            zw.start_file("zeros.bin", opts).unwrap();
            // 2064 * 64 KiB = 129 MiB (> MAX_DECOMPRESSED_BYTES = 128 MiB) with honest ZIP header.
            let chunk = [0u8; 64 * 1024];
            for _ in 0..2064 {
                zw.write_all(&chunk).unwrap();
            }
            zw.finish().unwrap();
        }

        let err = validate_zip_archive(&zip_path).unwrap_err();
        match &err {
            SelfUpdateError::InvalidArchive(msg) => {
                assert!(
                    msg.contains("128 MiB"),
                    "expected 128 MiB decompression cap error, got: {msg}"
                );
            }
            other => panic!("expected InvalidArchive(128 MiB cap), got {other:?}"),
        }

        let _ = fs::remove_dir_all(&root);
    }

    // --- 14. F7: staging .part -> .zip finalize rename retries transient PermissionDenied ---

    #[test]
    fn download_retries_transient_permission_denied_on_part_finalize_rename() {
        let root = unique_temp_dir("f7_part_retry");
        let data_dir = root.join("data");
        let exe_path = root.join("app").join("NemBlitzCaller.exe");
        fs::create_dir_all(exe_path.parent().unwrap()).unwrap();
        fs::write(&exe_path, make_valid_pe(b"v0.9.2")).unwrap();

        let cfg = test_config(data_dir, &[]);
        let zip_bytes = build_zip_bytes(&[(
            "NemBlitzCaller.exe",
            &make_valid_pe(b"v1.0.0"),
            CompressionMethod::Stored,
        )]);
        let zip_hash = sha256_hex(&zip_bytes);
        let sums = format!("{zip_hash}  NemBlitzCaller-v1.0.0-windows-x64.zip\n");

        let transport = FnTransport(Box::new(move |url| {
            if url.ends_with("SHA256SUMS.txt") {
                Ok((Box::new(io::Cursor::new(sums.as_bytes().to_vec())), None))
            } else {
                Ok((
                    Box::new(io::Cursor::new(zip_bytes.clone())),
                    Some(zip_bytes.len() as u64),
                ))
            }
        }));

        let files = FaultFileOps::default();
        files.fail_transient("rename_from", ".part", 1);
        let cancel = AtomicBool::new(false);

        let staged = download_and_stage_with(
            &cfg,
            TargetPlatform::Windows,
            "1.0.0",
            &[],
            &exe_path,
            601,
            &transport,
            &files,
            &cancel,
            |_| {},
            || {},
        )
        .unwrap();
        assert!(staged.zip_path.is_file());

        let _ = fs::remove_dir_all(&root);
    }

    // --- 15. Windows shell icon-cache refresh hook ordering & failure gating ---

    #[test]
    fn windows_swap_notifies_shell_icon_cache_refresh_strictly_after_swap_and_not_on_failure() {
        struct RecordingLauncher {
            target_path: PathBuf,
            fail_launch: bool,
            events: Mutex<Vec<(&'static str, Vec<u8>)>>,
        }

        impl Launcher for RecordingLauncher {
            fn spawn_windows(
                &self,
                _exe_path: &Path,
                _args: &[String],
                _cwd: Option<&Path>,
            ) -> Result<(), SelfUpdateError> {
                let on_disk = fs::read(&self.target_path).unwrap_or_default();
                self.events.lock().unwrap().push(("spawn", on_disk));
                if self.fail_launch {
                    return Err(SelfUpdateError::LaunchFailed(
                        "simulated launch fail".into(),
                    ));
                }
                Ok(())
            }

            fn open_macos_bundle(
                &self,
                _full_bundle_path: &Path,
                _args: &[String],
            ) -> Result<(), SelfUpdateError> {
                let on_disk = fs::read(&self.target_path).unwrap_or_default();
                self.events.lock().unwrap().push(("open_macos", on_disk));
                Ok(())
            }

            fn notify_shell_icon_cache_refresh(&self) {
                let on_disk = fs::read(&self.target_path).unwrap_or_default();
                self.events.lock().unwrap().push(("refresh", on_disk));
            }
        }

        let root = unique_temp_dir("icon_refresh_hook");
        let app_dir = root.join("app");
        let stage_dir = root.join("stage");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&stage_dir).unwrap();

        let old_pe = make_valid_pe(b"old-icon-v1");
        let new_pe = make_valid_pe(b"new-icon-v2");
        let exe_path = app_dir.join("NemBlitzCaller.exe");
        fs::write(&exe_path, &old_pe).unwrap();

        let zip_bytes =
            build_zip_bytes(&[("NemBlitzCaller.exe", &new_pe, CompressionMethod::Stored)]);
        let zip_path = stage_dir.join("NemBlitzCaller-v1.0.0-windows-x64.zip");
        fs::write(&zip_path, &zip_bytes).unwrap();

        let cfg = test_config(root.join("data"), &[]);
        let staged = StagedUpdate {
            version: "1.0.0".to_string(),
            sha256_hex: sha256_hex(&zip_bytes),
            zip_path: zip_path.clone(),
            staging_dir: stage_dir.clone(),
            install_target: exe_path.clone(),
            companions_to_swap: Vec::new(),
        };

        // (a) Placement failure -> refresh MUST NOT fire.
        let fail_place = FaultFileOps::default();
        fail_place.fail_permanent("rename_from", "NemBlitzCaller.exe.new.701");
        let rec_place = RecordingLauncher {
            target_path: exe_path.clone(),
            fail_launch: false,
            events: Mutex::new(Vec::new()),
        };
        let err = apply_staged_update_with(
            &cfg,
            TargetPlatform::Windows,
            &staged,
            701,
            None,
            instant_retry(3),
            &fail_place,
            &RealExtractor,
            &rec_place,
        )
        .unwrap_err();
        assert!(matches!(err, SelfUpdateError::SwapFailed(_)));
        assert!(
            rec_place.events.lock().unwrap().is_empty(),
            "icon refresh must not fire when swap placement fails"
        );
        assert_eq!(fs::read(&exe_path).unwrap(), old_pe);

        // (b) Launch failure (rolled back) -> refresh MUST NOT fire.
        let rec_launch_fail = RecordingLauncher {
            target_path: exe_path.clone(),
            fail_launch: true,
            events: Mutex::new(Vec::new()),
        };
        let err2 = apply_staged_update_with(
            &cfg,
            TargetPlatform::Windows,
            &staged,
            702,
            None,
            instant_retry(3),
            &RealFileOps,
            &RealExtractor,
            &rec_launch_fail,
        )
        .unwrap_err();
        assert!(matches!(err2, SelfUpdateError::LaunchFailed(_)));
        {
            let ev = rec_launch_fail.events.lock().unwrap();
            assert_eq!(ev.len(), 1);
            assert_eq!(ev[0].0, "spawn");
        }
        assert_eq!(fs::read(&exe_path).unwrap(), old_pe);

        // (c) Happy path -> refresh fires strictly AFTER new binary is on disk AND spawn succeeded.
        let rec_ok = RecordingLauncher {
            target_path: exe_path.clone(),
            fail_launch: false,
            events: Mutex::new(Vec::new()),
        };
        apply_staged_update_with(
            &cfg,
            TargetPlatform::Windows,
            &staged,
            703,
            None,
            instant_retry(3),
            &RealFileOps,
            &RealExtractor,
            &rec_ok,
        )
        .unwrap();
        {
            let ev = rec_ok.events.lock().unwrap();
            assert_eq!(ev.len(), 2);
            assert_eq!(ev[0], ("spawn", new_pe.clone()));
            assert_eq!(ev[1], ("refresh", new_pe.clone()));
        }

        // (d) Default no-op on RealLauncher is safely callable without panicking.
        RealLauncher.notify_shell_icon_cache_refresh();

        let _ = fs::remove_dir_all(&root);
    }
}
