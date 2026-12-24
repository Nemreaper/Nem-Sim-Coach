//! Non-blocking HTTPS update notifier for Nem Sim Coach.
//!
//! Security model:
//! - Background non-blocking HTTPS check against GitHub Releases (`releases/latest`)
//! - Pure-Rust TLS (`ureq` + `rustls`/`ring` + WebPKI roots), zero OpenSSL/native-tls
//! - Automatic redirects disabled (`max_redirects(0)`); manual hop-by-hop redirect validation
//!   against a strict GitHub host allowlist (`api.github.com`, `github.com`, HTTPS only, no
//!   userinfo, no IP literals, no non-default ports, max 5 hops)
//! - Bounded streaming reads with `Arc<AtomicBool>` cancellation (64 KiB JSON cap)
//! - Notify-only UX: opens the verified `https://github.com/Nemreaper/Nem-Sim-Coach/releases/...`
//!   page in the user's default browser (never downloads or replaces executables)
use crate::engine_mgr::{self, FetchError};
use serde::Deserialize;
use std::fmt;
use std::io::{self, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};
use url::{Host, Url};

/// Verbatim microcopy for update notifications and manual checks.
pub mod copy {
    use super::SemVer;

    pub const BTN_CHECK_FOR_UPDATES: &str = "Check for updates";
    pub const STATUS_CHECKING: &str = "Checking for updates…";
    pub const LINK_RELEASE_NOTES: &str = "Release notes";
    pub const BTN_DOWNLOAD_GITHUB: &str = "Download on GitHub";
    pub const BTN_RETRY: &str = "Retry";
    pub const BTN_OPEN_GITHUB_RELEASE: &str = "Open GitHub Release";

    pub const ERR_CHECK_FAILED: &str =
        "Couldn't check for updates. Check your connection and try again, or open GitHub Releases.";

    pub fn top_bar_pill(version: SemVer) -> String {
        format!("Update v{version}")
    }

    pub fn up_to_date(version: &str) -> String {
        format!("Up to date (v{version})")
    }

    pub fn version_available(version: SemVer) -> String {
        format!("Version v{version} is available.")
    }
}

pub const GITHUB_RELEASES_LATEST_API: &str =
    "https://api.github.com/repos/Nemreaper/Nem-Sim-Coach/releases/latest";
pub const GITHUB_RELEASES_FALLBACK_URL: &str =
    "https://github.com/Nemreaper/Nem-Sim-Coach/releases/latest";
pub const UPDATER_USER_AGENT: &str = concat!("Nem-Sim-Coach/", env!("CARGO_PKG_VERSION"));
pub const GITHUB_ACCEPT_HEADER: &str = "application/vnd.github+json";

pub const ALLOWED_UPDATER_HOSTS: [&str; 2] = ["api.github.com", "github.com"];

pub const MAX_REDIRECTS: usize = 5;
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

/// Short per-read / per-write socket timeout so cancellation wakes stalled connections promptly (~2s).
pub const UPDATER_PER_READ_TIMEOUT: Duration = Duration::from_secs(2);
pub const UPDATER_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const UPDATER_METADATA_TIMEOUT: Duration = Duration::from_secs(15);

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: SemVer,
    pub tag: String,
    pub summary: String,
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
}

/// Validates a URL against the strict updater security policy:
/// - HTTPS only
/// - No userinfo (`user@`)
/// - No IPv4/IPv6 literals
/// - No non-default ports
/// - Host strictly in `ALLOWED_UPDATER_HOSTS` (`api.github.com`, `github.com`)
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
/// a strict newer non-draft, non-prerelease version exists.
pub fn parse_github_release(
    json: &[u8],
    current_version: &str,
) -> Result<Option<ReleaseInfo>, String> {
    let current = SemVer::parse_strict(current_version)
        .ok_or_else(|| format!("invalid current app version '{current_version}'"))?;
    let payload: GhReleasePayload =
        serde_json::from_slice(json).map_err(|e| format!("invalid release JSON: {e}"))?;
    if payload.draft || payload.prerelease {
        return Ok(None);
    }
    let Some(latest) = SemVer::parse_tag(&payload.tag_name) else {
        return Ok(None);
    };
    if latest <= current {
        return Ok(None);
    }
    let tag = format!("v{latest}");
    let release_notes_url =
        format!("https://github.com/Nemreaper/Nem-Sim-Coach/releases/tag/{tag}");
    let summary = summarize_release_body(payload.body.as_deref());
    Ok(Some(ReleaseInfo {
        version: latest,
        tag,
        summary,
        release_notes_url,
    }))
}

/// Builds a pure-Rust TLS `ureq::Agent` configured for update metadata checks:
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
        .timeout_recv_body(Some(UPDATER_METADATA_TIMEOUT))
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
#[allow(clippy::too_many_arguments)]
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

/// Validates that a URL is strictly a safe `Nemreaper/Nem-Sim-Coach` GitHub Releases page URL.
pub fn is_safe_release_notes_url(raw: &str) -> bool {
    if !raw.starts_with("https://github.com/Nemreaper/Nem-Sim-Coach/releases/") {
        return false;
    }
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

/// Opens a strictly validated GitHub Release URL for Nem-Sim-Coach in the default browser.
pub fn open_github_release_url(raw_url: Option<&str>) -> Result<(), String> {
    let safe_url = raw_url
        .filter(|u| is_safe_release_notes_url(u))
        .unwrap_or(GITHUB_RELEASES_FALLBACK_URL);
    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use std::ptr;

        const SW_SHOWNORMAL: i32 = 1;

        #[link(name = "shell32")]
        unsafe extern "system" {
            fn ShellExecuteW(
                hwnd: *mut core::ffi::c_void,
                operation: *const u16,
                file: *const u16,
                parameters: *const u16,
                directory: *const u16,
                show_cmd: i32,
            ) -> isize;
        }

        let op: Vec<u16> = OsStr::new("open")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let target: Vec<u16> = OsStr::new(safe_url)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `op` and `target` are NUL-terminated UTF-16 strings that outlive the FFI call.
        let rc = unsafe {
            ShellExecuteW(
                ptr::null_mut(),
                op.as_ptr(),
                target.as_ptr(),
                ptr::null(),
                ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if rc <= 32 {
            return Err(format!("ShellExecuteW failed with code {rc}"));
        }
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(safe_url)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(safe_url)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdatePhase {
    Idle,
    Checking { manual: bool },
    UpToDate { version: String },
    Available(ReleaseInfo),
    Error { message: String, details: Option<String> },
}

pub enum UpdaterMsg {
    CheckUpToDate { manual: bool },
    CheckFound { release: ReleaseInfo, manual: bool },
    CheckFailed { manual: bool, details: String },
    Cancelled,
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
            Ok(_) => match parse_github_release(&bytes, current_app_version()) {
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

/// UI-facing controller for background update checks, snooze state, and drawer visibility.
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
    }
}

impl UpdaterController {
    pub fn is_busy(&self) -> bool {
        matches!(self.phase, UpdatePhase::Checking { .. })
    }

    pub fn start_check(&mut self, manual: bool, ctx: &eframe::egui::Context) {
        if self.is_busy() {
            return;
        }
        if manual {
            self.snoozed_version = None;
        }
        self.phase = UpdatePhase::Checking { manual };
        self.job = Some(start_update_check(manual, ctx.clone()));
    }

    pub fn snooze_current(&mut self) {
        if let Some(ver) = self.active_version() {
            self.snoozed_version = Some(ver);
        }
        self.drawer_open = false;
    }

    pub fn dismiss_error(&mut self) {
        self.drawer_open = false;
        if let Some(rel) = self.last_known_release.clone() {
            self.phase = UpdatePhase::Available(rel);
        } else {
            self.phase = UpdatePhase::Idle;
        }
    }

    pub fn active_version(&self) -> Option<SemVer> {
        match &self.phase {
            UpdatePhase::Available(r) => Some(r.version),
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
            _ => None,
        }
    }

    /// Polls background update check messages.
    pub fn poll(&mut self) {
        let mut finished = false;
        let mut disconnected = false;
        let mut msgs = Vec::new();
        if let Some(job) = &self.job {
            loop {
                match job.rx.try_recv() {
                    Ok(msg) => msgs.push(msg),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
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
                        };
                        self.drawer_open = true;
                    } else {
                        // Silent background startup failure: zero noise when offline.
                        self.phase = UpdatePhase::Idle;
                    }
                }
                UpdaterMsg::Cancelled => {
                    finished = true;
                    self.phase = UpdatePhase::Idle;
                }
            }
        }
        if disconnected && !finished {
            finished = true;
            if let UpdatePhase::Checking { manual } = self.phase {
                if manual {
                    self.phase = UpdatePhase::Error {
                        message: copy::ERR_CHECK_FAILED.into(),
                        details: Some("update check worker disconnected unexpectedly".into()),
                    };
                    self.drawer_open = true;
                } else {
                    self.phase = UpdatePhase::Idle;
                }
            }
        }
        if finished {
            self.job = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_strict_parsing_and_comparison() {
        assert_eq!(
            SemVer::parse_strict("0.4.1"),
            Some(SemVer {
                major: 0,
                minor: 4,
                patch: 1
            })
        );
        assert_eq!(
            SemVer::parse_tag("v1.2.3"),
            Some(SemVer {
                major: 1,
                minor: 2,
                patch: 3
            })
        );
        assert!(SemVer::parse_strict("0.4.1").unwrap() > SemVer::parse_strict("0.4.0").unwrap());
        assert!(SemVer::parse_strict("0.10.0").unwrap() > SemVer::parse_strict("0.9.9").unwrap());

        for bad in [
            "",
            "v0.4.1",
            "0.4",
            "0.4.1.0",
            "0.4.1-beta.1",
            "0.4.1+build",
            "01.2.3",
            "1.02.3",
            "1.2.03",
            " 1.2.3",
            "1.2.3 ",
        ] {
            assert_eq!(SemVer::parse_strict(bad), None, "expected None for '{bad}'");
        }
        assert_eq!(SemVer::parse_tag("V1.2.3"), None);
        assert_eq!(SemVer::parse_tag("1.2.3"), None);
    }

    #[test]
    fn github_release_parser_filters_draft_prerelease_older_and_malformed() {
        let valid_json = br###"{
            "tag_name": "v0.5.0",
            "draft": false,
            "prerelease": false,
            "body": "## What's Changed\n- Added Defender-safe update notifier\n- Polished Sim tab"
        }"###;
        let rel = parse_github_release(valid_json, "0.4.1")
            .unwrap()
            .expect("newer release should be parsed");
        assert_eq!(rel.version, SemVer::parse_strict("0.5.0").unwrap());
        assert_eq!(rel.tag, "v0.5.0");
        assert_eq!(rel.summary, "Added Defender-safe update notifier");
        assert_eq!(
            rel.release_notes_url,
            "https://github.com/Nemreaper/Nem-Sim-Coach/releases/tag/v0.5.0"
        );
        assert!(is_safe_release_notes_url(&rel.release_notes_url));

        // Same or older version -> None
        assert_eq!(parse_github_release(valid_json, "0.5.0").unwrap(), None);
        assert_eq!(parse_github_release(valid_json, "0.6.0").unwrap(), None);

        // Draft / prerelease / malformed tag -> None
        for payload in [
            br#"{"tag_name":"v0.5.0","draft":true,"prerelease":false}"#.as_slice(),
            br#"{"tag_name":"v0.5.0","draft":false,"prerelease":true}"#.as_slice(),
            br#"{"tag_name":"v0.5.0-rc1","draft":false,"prerelease":false}"#.as_slice(),
            br#"{"tag_name":"release-0.5.0","draft":false,"prerelease":false}"#.as_slice(),
        ] {
            assert_eq!(parse_github_release(payload, "0.4.1").unwrap(), None);
        }
    }

    #[test]
    fn github_release_parser_rejects_whitespace_padded_tag_names() {
        for payload in [
            br#"{"tag_name":" v0.5.0 ","draft":false,"prerelease":false}"#.as_slice(),
            br#"{"tag_name":" v0.5.0","draft":false,"prerelease":false}"#.as_slice(),
            br#"{"tag_name":"v0.5.0 ","draft":false,"prerelease":false}"#.as_slice(),
            br#"{"tag_name":"v0.5.0\n","draft":false,"prerelease":false}"#.as_slice(),
            br#"{"tag_name":"\tv0.5.0","draft":false,"prerelease":false}"#.as_slice(),
        ] {
            assert_eq!(parse_github_release(payload, "0.4.1").unwrap(), None);
        }
    }

    #[test]
    fn redirect_hop_allowlist_and_ssrf_rejection() {
        let ok_urls = [
            "https://api.github.com/repos/Nemreaper/Nem-Sim-Coach/releases/latest",
            "https://github.com/Nemreaper/Nem-Sim-Coach/releases/tag/v0.5.0",
        ];
        for u in ok_urls {
            assert!(validate_updater_url(u).is_ok(), "expected valid URL: {u}");
        }

        let bad_urls = [
            "http://api.github.com/repos/Nemreaper/Nem-Sim-Coach/releases/latest",
            "https://objects.githubusercontent.com/some/file.zip",
            "https://release-assets.githubusercontent.com/some/file.zip",
            "https://evil.example/releases/latest",
            "https://user:pass@api.github.com/repos/Nemreaper/Nem-Sim-Coach/releases/latest",
            "https://api.github.com:8443/repos/Nemreaper/Nem-Sim-Coach/releases/latest",
            "https://127.0.0.1/releases/latest",
            "https://[::1]/releases/latest",
            "https://github.com/Nemreaper/../evil",
            "https://github.com/Nemreaper/%2e%2e/evil",
            "https://github.com/Nemreaper/Nem-Sim-Coach\\evil",
            "https://github.com/Nemreaper/Nem-Sim-Coach%00",
        ];
        for b in bad_urls {
            assert!(
                validate_updater_url(b).is_err(),
                "expected invalid URL to be rejected: {b}"
            );
        }

        let base = Url::parse(GITHUB_RELEASES_LATEST_API).unwrap();
        assert!(
            validate_updater_redirect_hop(&base, "https://github.com/Nemreaper/Nem-Sim-Coach/releases/latest")
                .is_ok()
        );
        assert!(validate_updater_redirect_hop(&base, "http://github.com/a").is_err());
        assert!(validate_updater_redirect_hop(&base, "https://attacker.example/a").is_err());
        assert!(validate_updater_redirect_hop(&base, "https://127.0.0.1/a").is_err());

        // Max redirect hop cap (5 allowed, 6 rejected)
        assert!(
            validate_redirect_chain(
                GITHUB_RELEASES_LATEST_API,
                &[
                    "https://github.com/1",
                    "https://github.com/2",
                    "https://github.com/3",
                    "https://github.com/4",
                    "https://github.com/5",
                ]
            )
            .is_ok()
        );
        assert!(
            validate_redirect_chain(
                GITHUB_RELEASES_LATEST_API,
                &[
                    "https://github.com/1",
                    "https://github.com/2",
                    "https://github.com/3",
                    "https://github.com/4",
                    "https://github.com/5",
                    "https://github.com/6",
                ]
            )
            .is_err()
        );
    }

    #[test]
    fn snooze_and_release_notes_url_safety_and_verbatim_copy() {
        assert_eq!(copy::BTN_CHECK_FOR_UPDATES, "Check for updates");
        assert_eq!(copy::BTN_DOWNLOAD_GITHUB, "Download on GitHub");
        assert_eq!(copy::LINK_RELEASE_NOTES, "Release notes");
        assert_eq!(copy::up_to_date("0.4.1"), "Up to date (v0.4.1)");
        assert_eq!(
            copy::version_available(SemVer::parse_strict("0.5.0").unwrap()),
            "Version v0.5.0 is available."
        );
        assert_eq!(
            copy::top_bar_pill(SemVer::parse_strict("0.5.0").unwrap()),
            "Update v0.5.0"
        );

        assert!(is_safe_release_notes_url(
            "https://github.com/Nemreaper/Nem-Sim-Coach/releases/tag/v0.5.0"
        ));
        assert!(is_safe_release_notes_url(GITHUB_RELEASES_FALLBACK_URL));
        for bad in [
            "https://github.com/OtherUser/Nem-Sim-Coach/releases/tag/v0.5.0",
            "https://github.com/Nemreaper/Nem-Sim-Coach/releases/tag/v0.5.0?foo=bar",
            "https://github.com/Nemreaper/Nem-Sim-Coach/releases/tag/v0.5.0#frag",
            "https://github.com/Nemreaper/Nem-Sim-Coach/releases/tag/v0.5.0&calc",
            "http://github.com/Nemreaper/Nem-Sim-Coach/releases/tag/v0.5.0",
        ] {
            assert!(
                !is_safe_release_notes_url(bad),
                "expected unsafe release URL to be rejected: {bad}"
            );
        }

        let release = ReleaseInfo {
            version: SemVer::parse_strict("0.5.0").unwrap(),
            tag: "v0.5.0".into(),
            summary: "Update notifier".into(),
            release_notes_url: "https://github.com/Nemreaper/Nem-Sim-Coach/releases/tag/v0.5.0"
                .into(),
        };
        let mut ctrl = UpdaterController::default();
        ctrl.phase = UpdatePhase::Available(release);
        ctrl.drawer_open = true;
        assert_eq!(ctrl.top_bar_pill_text().as_deref(), Some("Update v0.5.0"));
        ctrl.snooze_current();
        assert!(!ctrl.drawer_open);
        assert_eq!(ctrl.top_bar_pill_text(), None);
    }

    #[test]
    fn short_read_timeout_retries_then_aborts_promptly_on_cancel_and_deadline() {
        struct FlakyReader<'a> {
            timeouts_left: usize,
            payload: &'a [u8],
            sent: bool,
        }
        impl Read for FlakyReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.timeouts_left > 0 {
                    self.timeouts_left -= 1;
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "slice timeout"));
                }
                if self.sent {
                    return Ok(0);
                }
                let n = self.payload.len().min(buf.len());
                buf[..n].copy_from_slice(&self.payload[..n]);
                self.sent = true;
                Ok(n)
            }
        }

        let cancel = AtomicBool::new(false);
        let mut reader = FlakyReader {
            timeouts_left: 2,
            payload: b"hello-updater",
            sent: false,
        };
        let mut out = Vec::new();
        let n = read_stream_with_cancel_and_deadline(
            &mut reader,
            &mut out,
            1024,
            None,
            &cancel,
            Instant::now() + Duration::from_secs(5),
            |_, _| {},
        )
        .unwrap();
        assert_eq!(n, 13);
        assert_eq!(out, b"hello-updater");

        // Cancel stops immediately
        cancel.store(true, Ordering::Relaxed);
        let mut reader2 = FlakyReader {
            timeouts_left: 10,
            payload: b"never",
            sent: false,
        };
        let mut out2 = Vec::new();
        let err = read_stream_with_cancel_and_deadline(
            &mut reader2,
            &mut out2,
            1024,
            None,
            &cancel,
            Instant::now() + Duration::from_secs(5),
            |_, _| {},
        )
        .unwrap_err();
        assert!(matches!(err, FetchError::Cancelled));

        // Cap exceeded rejects
        let cancel3 = AtomicBool::new(false);
        let mut reader3 = FlakyReader {
            timeouts_left: 0,
            payload: b"0123456789abcdef",
            sent: false,
        };
        let mut out3 = Vec::new();
        let err3 = read_stream_with_cancel_and_deadline(
            &mut reader3,
            &mut out3,
            8,
            None,
            &cancel3,
            Instant::now() + Duration::from_secs(5),
            |_, _| {},
        )
        .unwrap_err();
        assert!(matches!(err3, FetchError::TooLarge(8)));
    }

    #[test]
    fn b1_parse_github_release_handles_empty_truncated_invalid_utf8_missing_tag_and_overflow_semver() {
        assert!(parse_github_release(b"", "0.7.0").is_err());
        assert!(parse_github_release(b"{\"tag_name\":\"v0.8.0\"", "0.7.0").is_err());
        assert!(parse_github_release(&[0xFF, 0xFE, 0x00], "0.7.0").is_err());
        assert!(parse_github_release(b"{}", "0.7.0").is_err());
        // Overflowing u64 component in tag_name -> safely returns Ok(None) (ignored, no panic).
        assert_eq!(
            parse_github_release(b"{\"tag_name\":\"v99999999999999999999.0.0\"}", "0.7.0").unwrap(),
            None
        );
    }

    #[test]
    fn b1_updater_controller_poll_handles_manual_vs_silent_failure_and_disconnect() {
        // Silent background failure stays Idle and keeps drawer closed.
        let mut ctrl = UpdaterController::default();
        let (tx, rx) = channel();
        ctrl.phase = UpdatePhase::Checking { manual: false };
        ctrl.job = Some(UpdaterJobHandle {
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
        });
        tx.send(UpdaterMsg::CheckFailed {
            manual: false,
            details: "offline".into(),
        })
        .unwrap();
        ctrl.poll();
        assert_eq!(ctrl.phase, UpdatePhase::Idle);
        assert!(!ctrl.drawer_open);

        // Manual failure surfaces Error and opens drawer.
        let (tx2, rx2) = channel();
        ctrl.phase = UpdatePhase::Checking { manual: true };
        ctrl.job = Some(UpdaterJobHandle {
            rx: rx2,
            cancel: Arc::new(AtomicBool::new(false)),
        });
        tx2.send(UpdaterMsg::CheckFailed {
            manual: true,
            details: "HTTP 500".into(),
        })
        .unwrap();
        ctrl.poll();
        assert!(matches!(ctrl.phase, UpdatePhase::Error { .. }));
        assert!(ctrl.drawer_open);

        // Disconnected channel on manual check surfaces Error cleanly.
        let (tx3, rx3) = channel::<UpdaterMsg>();
        drop(tx3);
        ctrl.phase = UpdatePhase::Checking { manual: true };
        ctrl.job = Some(UpdaterJobHandle {
            rx: rx3,
            cancel: Arc::new(AtomicBool::new(false)),
        });
        ctrl.poll();
        assert!(matches!(ctrl.phase, UpdatePhase::Error { .. }));
        assert!(ctrl.job.is_none());
    }

    #[test]
    fn b1_stream_writer_storage_full_returns_fetch_io_error_cleanly() {
        struct StorageFullWriter {
            limit: usize,
            written: usize,
        }
        impl Write for StorageFullWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if self.written >= self.limit {
                    return Err(io::Error::new(
                        io::ErrorKind::StorageFull,
                        "simulated disk full",
                    ));
                }
                let take = (self.limit - self.written).min(buf.len());
                self.written += take;
                Ok(take)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let cancel = AtomicBool::new(false);
        let mut reader = io::Cursor::new(vec![b'x'; 128]);
        let mut writer = StorageFullWriter {
            limit: 32,
            written: 0,
        };
        let err = read_stream_with_cancel_and_deadline(
            &mut reader,
            &mut writer,
            1024,
            Some(128),
            &cancel,
            Instant::now() + Duration::from_secs(5),
            |_, _| {},
        )
        .unwrap_err();
        assert!(
            matches!(err, FetchError::Io(ref s) if s.contains("simulated disk full")),
            "expected FetchError::Io on StorageFull, got: {err:?}"
        );
    }
}
