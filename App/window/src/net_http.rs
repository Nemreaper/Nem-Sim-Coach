//! Unified hardened HTTPS client, SSRF/redirect URL allowlists, shutdown-based rapid stream
//! cancellation, dynamic package-version User-Agent, and Defender-safe native URL opening.
use std::io::{self, Read, Write};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::time::{Duration, Instant};
use url::{Host, Url};

pub const USER_AGENT: &str = concat!("Nem-Sim-Coach/", env!("CARGO_PKG_VERSION"));
pub const MAX_REDIRECTS: usize = 5;
pub const HTTP_OVERALL_TIMEOUT: Duration = Duration::from_secs(120);
pub const UPDATER_PER_READ_TIMEOUT: Duration = Duration::from_secs(2);
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(100);

pub const RAIDBOTS_EQUIPPABLE_PATH: &str = "/static/data/live/equippable-items.json";
pub const RAIDBOTS_EQUIPPABLE_FULL_PATH: &str = engine::raidbots_cdn::RAIDBOTS_EQUIPPABLE_FULL_PATH;
pub const RAIDBOTS_INSTANCES_PATH: &str = "/static/data/live/instances.json";
pub const RAIDBOTS_BONUSES_PATH: &str = engine::raidbots_cdn::RAIDBOTS_BONUSES_PATH;
pub const RAIDBOTS_TALENTS_PATH: &str = engine::raidbots_cdn::RAIDBOTS_TALENTS_PATH;
pub const RAIDBOTS_ENCHANTMENTS_PATH: &str = engine::raidbots_cdn::RAIDBOTS_ENCHANTMENTS_PATH;
pub const RAIDBOTS_EQUIPPABLE_URL: &str =
    "https://www.raidbots.com/static/data/live/equippable-items.json";
pub const RAIDBOTS_INSTANCES_URL: &str = "https://www.raidbots.com/static/data/live/instances.json";
pub const RAIDBOTS_BONUSES_URL: &str = engine::raidbots_cdn::RAIDBOTS_BONUSES_URL;
pub const WAGO_BUILDS_PATH: &str = engine::raidbots_cdn::WAGO_BUILDS_PATH;
pub const WAGO_BUILDS_URL: &str = engine::raidbots_cdn::WAGO_BUILDS_URL;

pub const ALLOWED_GITHUB_HOSTS: [&str; 2] = ["api.github.com", "github.com"];

static RUSTLS_INIT: Once = Once::new();

pub fn ensure_rustls_provider() {
    RUSTLS_INIT.call_once(|| {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UrlPolicy<'a> {
    /// Strict HTTPS-only for `www.raidbots.com` / `raidbots.com` on any allowlisted static or
    /// report endpoint.
    #[cfg_attr(not(test), allow(dead_code))]
    StrictRaidbotsHttps,
    /// Strict HTTPS-only for `www.raidbots.com` / `raidbots.com` pinned to one exact allowlisted
    /// static JSON endpoint path, with no query string or fragment.
    RaidbotsStatic(&'static str),
    /// Strict HTTPS-only for `www.raidbots.com` / `raidbots.com` pinned to one exact report
    /// `/simbot/report/<id>/data.json` endpoint, with no query string or fragment.
    RaidbotsReport(&'a str),
    /// Strict HTTPS-only for `api.github.com` / `github.com` release metadata and release pages.
    GitHubReleases,
    /// Strict HTTPS-only for `https://wago.tools/api/builds` with no query string or fragment.
    WagoBuilds,
    /// Strict HTTPS-only for `https://bloodmallet.com/chart/get/{chart}/{fightStyle}/{wowClass}/{wowSpec}`
    /// with validated path slugs and no query string or fragment.
    BloodmalletChart,
}

/// Returns true iff `id` is a valid Raidbots report ID (10..=64 ASCII alphanumeric chars).
pub fn is_valid_raidbots_report_id(id: &str) -> bool {
    (10..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Returns true iff `path` is one of the exact allowlisted Raidbots static catalog paths.
pub fn is_allowed_raidbots_static_path(path: &str) -> bool {
    matches!(
        path,
        RAIDBOTS_EQUIPPABLE_PATH
            | RAIDBOTS_EQUIPPABLE_FULL_PATH
            | RAIDBOTS_INSTANCES_PATH
            | RAIDBOTS_BONUSES_PATH
            | RAIDBOTS_TALENTS_PATH
            | RAIDBOTS_ENCHANTMENTS_PATH
    )
}

/// Returns true iff `path` is one of the exact allowlisted Raidbots endpoints.
pub fn is_allowed_raidbots_path(path: &str) -> bool {
    if is_allowed_raidbots_static_path(path) {
        return true;
    }
    if let Some(rest) = path.strip_prefix("/simbot/report/")
        && let Some(id) = rest.strip_suffix("/data.json")
    {
        return is_valid_raidbots_report_id(id);
    }
    false
}

/// Returns true iff `path` is a valid Bloodmallet public JSON chart path
/// (`/chart/get/{chart}/{fightStyle}/{wowClass}/{wowSpec}`).
pub fn is_allowed_bloodmallet_chart_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/chart/get/") else {
        return false;
    };
    let mut parts = rest.split('/');
    let (Some(chart), Some(fight_style), Some(wow_class), Some(wow_spec), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return false;
    };
    engine::bloodmallet::BloodmalletChartKind::parse_slug(chart).is_some()
        && engine::bloodmallet::is_valid_bloodmallet_slug(fight_style)
        && engine::bloodmallet::is_valid_bloodmallet_slug(wow_class)
        && engine::bloodmallet::is_valid_bloodmallet_slug(wow_spec)
}

/// Validates a URL against the strict HTTPS-only host, scheme, port, userinfo, endpoint, and
/// traversal allowlist. Zero non-HTTPS URLs are ever permitted.
pub fn validate_https_url(raw: &str, policy: UrlPolicy<'_>) -> Result<Url, String> {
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

    match policy {
        UrlPolicy::GitHubReleases => {
            if !ALLOWED_GITHUB_HOSTS.contains(&host.as_str()) {
                return Err(format!("host '{host}' is not in GitHub allowlist"));
            }
            Ok(url)
        }
        UrlPolicy::WagoBuilds => {
            if host != "wago.tools" {
                return Err(format!("host '{host}' is not in Wago allowlist"));
            }
            if url.query().is_some() {
                return Err("Wago URLs must not contain a query string".into());
            }
            if url.fragment().is_some() {
                return Err("Wago URLs must not contain a fragment".into());
            }
            if path != WAGO_BUILDS_PATH {
                return Err(format!(
                    "Wago path '{path}' does not match expected '{WAGO_BUILDS_PATH}'"
                ));
            }
            Ok(url)
        }
        UrlPolicy::BloodmalletChart => {
            if host != "bloodmallet.com" {
                return Err(format!("host '{host}' is not in Bloodmallet allowlist"));
            }
            if url.query().is_some() {
                return Err("Bloodmallet URLs must not contain a query string".into());
            }
            if url.fragment().is_some() {
                return Err("Bloodmallet URLs must not contain a fragment".into());
            }
            if !is_allowed_bloodmallet_chart_path(path) {
                return Err(format!(
                    "Bloodmallet path '{path}' is not an allowed /chart/get/{{chart}}/{{fightStyle}}/{{wowClass}}/{{wowSpec}} endpoint"
                ));
            }
            Ok(url)
        }
        UrlPolicy::StrictRaidbotsHttps
        | UrlPolicy::RaidbotsStatic(_)
        | UrlPolicy::RaidbotsReport(_) => {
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
                UrlPolicy::StrictRaidbotsHttps => {
                    if !is_allowed_raidbots_path(path) {
                        return Err(format!(
                            "Raidbots path '{path}' is not in endpoint allowlist"
                        ));
                    }
                    Ok(url)
                }
                UrlPolicy::RaidbotsStatic(expected_path) => {
                    if !is_allowed_raidbots_static_path(expected_path) {
                        return Err("unknown Raidbots static endpoint policy".into());
                    }
                    if path != expected_path {
                        return Err(format!(
                            "Raidbots static path '{path}' does not match expected '{expected_path}'"
                        ));
                    }
                    Ok(url)
                }
                UrlPolicy::RaidbotsReport(report_id) => {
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
                UrlPolicy::GitHubReleases | UrlPolicy::WagoBuilds | UrlPolicy::BloodmalletChart => {
                    unreachable!()
                }
            }
        }
    }
}

/// Resolves and validates a redirect `Location` header against `policy`.
pub fn validate_redirect_hop(
    current: &Url,
    location: &str,
    policy: UrlPolicy<'_>,
) -> Result<Url, String> {
    let loc = location.trim();
    if loc.is_empty() || loc.chars().any(|c| c.is_control()) {
        return Err("invalid redirect Location header".into());
    }
    let next = current
        .join(loc)
        .map_err(|e| format!("invalid redirect URL: {e}"))?;
    validate_https_url(next.as_str(), policy)
}

/// Builds a pure-Rust TLS `ureq::Agent` (`rustls`/`ring` + WebPKI roots) with zero auto-redirects.
pub fn build_http_agent(
    resolve_timeout: Duration,
    connect_timeout: Duration,
    per_read_timeout: Option<Duration>,
    recv_response_timeout: Duration,
    overall_timeout: Duration,
) -> ureq::Agent {
    ensure_rustls_provider();
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .root_certs(ureq::tls::RootCerts::WebPki)
        .build();
    let mut cfg = ureq::Agent::config_builder()
        .tls_config(tls)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_resolve(Some(resolve_timeout))
        .timeout_connect(Some(connect_timeout))
        .timeout_recv_response(Some(recv_response_timeout))
        .timeout_recv_body(Some(overall_timeout));
    if let Some(per_io) = per_read_timeout {
        cfg = cfg
            .timeout_per_read(Some(per_io))
            .timeout_per_write(Some(per_io));
    }
    ureq::Agent::new_with_config(cfg.build())
}

/// Default hardened `ureq::Agent` for Raidbots static/report downloads (30 s header wait, 120 s body).
pub fn build_default_http_agent() -> ureq::Agent {
    build_http_agent(
        Duration::from_secs(10),
        Duration::from_secs(20),
        None,
        Duration::from_secs(30),
        HTTP_OVERALL_TIMEOUT,
    )
}

/// Compact-timeout hardened `ureq::Agent` for GitHub Releases metadata checks
/// (5 s connect, 2 s per-read/header stall timeout, 15 s overall).
pub fn build_metadata_http_agent() -> ureq::Agent {
    build_http_agent(
        Duration::from_secs(5),
        Duration::from_secs(5),
        Some(UPDATER_PER_READ_TIMEOUT),
        Duration::from_secs(15),
        Duration::from_secs(15),
    )
}

#[derive(Clone, Copy, Debug)]
pub struct FetchOptions<'a> {
    pub max_bytes: u64,
    pub overall_timeout: Duration,
    /// Optional `(required_host, Accept header value)` sent only when the hop's host matches.
    pub accept_for_host: Option<(&'a str, &'a str)>,
}

impl FetchOptions<'_> {
    pub fn raidbots(max_bytes: u64) -> Self {
        Self {
            max_bytes,
            overall_timeout: HTTP_OVERALL_TIMEOUT,
            accept_for_host: None,
        }
    }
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

struct StreamReaderGuard<S: FnOnce()> {
    rx: Option<Receiver<io::Result<Vec<u8>>>>,
    shutdown_io: Option<S>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl<S: FnOnce()> StreamReaderGuard<S> {
    fn finish(mut self, abort_io: bool) {
        drop(self.rx.take());
        let shutdown = self.shutdown_io.take();
        let handle = self.handle.take();
        if abort_io {
            if let Some(shutdown) = shutdown {
                shutdown();
            }
            // Detach the reader thread on abort: on Windows, TCP FIN from `shutdown()` does not
            // wake a blocked `recv()` when a stalled peer ignores FIN, so joining here would block
            // the caller for up to the full socket timeout instead of cancelling in <= ~100 ms.
            drop(handle);
        } else if let Some(handle) = handle {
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
        // Detach on unwind/abort drop so callers never stall on an unresponsive peer.
        let _ = self.handle.take();
    }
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

/// Streams `reader` into `writer` via a bounded background channel so mid-body stalls wake
/// promptly on `cancel` (<= ~100 ms) even when a stalled peer ignores TCP FIN on Windows.
/// Normal EOF joins the reader thread cleanly; abort/cancel calls `shutdown_io` and detaches
/// so the caller returns immediately instead of blocking until the socket timeout expires.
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
    let aborted = std::sync::Arc::new(AtomicBool::new(false));
    let aborted_bg = aborted.clone();
    let handle = std::thread::spawn(move || {
        let mut buf = [0u8; 64 * 1024];
        loop {
            if aborted_bg.load(Ordering::Relaxed) || Instant::now() >= deadline {
                break;
            }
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
                Err(e) if is_retryable_read_timeout(&e) => {
                    if aborted_bg.load(Ordering::Relaxed) {
                        break;
                    }
                    if Instant::now() >= deadline {
                        let _ = tx.send(Err(e));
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
            aborted.store(true, Ordering::Relaxed);
            guard.finish(true);
            return Err(FetchError::Cancelled);
        }
        let now = Instant::now();
        if now >= deadline {
            aborted.store(true, Ordering::Relaxed);
            guard.finish(true);
            return Err(FetchError::Transport("request timed out".into()));
        }
        let wait = CANCEL_POLL_INTERVAL.min(deadline.saturating_duration_since(now));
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
                    aborted.store(true, Ordering::Relaxed);
                    guard.finish(true);
                    return Err(FetchError::TooLarge(max_bytes));
                }
                writer
                    .write_all(&chunk)
                    .map_err(|e| FetchError::Io(e.to_string()))?;
                on_progress(total, content_len);
            }
            Ok(Err(e)) => {
                aborted.store(true, Ordering::Relaxed);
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

/// Executes an HTTP GET on a background thread and polls `cancel` / `deadline` every
/// `CANCEL_POLL_INTERVAL` (100 ms) so stalled response headers cancel immediately even when a
/// peer ignores TCP FIN.
fn call_get_cancellable(
    req_agent: &ureq::Agent,
    url: &str,
    accept: Option<String>,
    if_none_match: Option<String>,
    cancel: &AtomicBool,
    deadline: Instant,
) -> Result<ureq::http::Response<ureq::Body>, FetchError> {
    let (tx, rx) = sync_channel::<Result<ureq::http::Response<ureq::Body>, ureq::Error>>(1);
    let call_agent = req_agent.clone();
    let url_owned = url.to_owned();
    let handle = std::thread::spawn(move || {
        let mut req = call_agent.get(&url_owned).header("User-Agent", USER_AGENT);
        if let Some(accept_val) = accept {
            req = req.header("Accept", &accept_val);
        }
        if let Some(etag) = if_none_match {
            req = req.header("If-None-Match", &etag);
        }
        let _ = tx.send(req.call());
    });

    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(rx);
            req_agent.clone().shutdown();
            drop(handle);
            return Err(FetchError::Cancelled);
        }
        let now = Instant::now();
        if now >= deadline {
            drop(rx);
            req_agent.clone().shutdown();
            drop(handle);
            return Err(FetchError::Transport("request timed out".into()));
        }
        let wait = CANCEL_POLL_INTERVAL.min(deadline.saturating_duration_since(now));
        match rx.recv_timeout(wait) {
            Ok(Ok(resp)) => {
                let _ = handle.join();
                return Ok(resp);
            }
            Ok(Err(e)) => {
                let _ = handle.join();
                if cancel.load(Ordering::Relaxed) {
                    return Err(FetchError::Cancelled);
                }
                return Err(FetchError::Transport(e.to_string()));
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                let _ = handle.join();
                if cancel.load(Ordering::Relaxed) {
                    return Err(FetchError::Cancelled);
                }
                return Err(FetchError::Transport(
                    "HTTP worker disconnected before sending headers".into(),
                ));
            }
        }
    }
}

/// Result of an ETag-conditional HTTPS fetch (`If-None-Match`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConditionalFetchResult {
    NotModified { etag: Option<String> },
    Modified { bytes: u64, etag: Option<String> },
}

#[allow(clippy::too_many_arguments)]
fn fetch_to_writer_conditional_with_url<W, F>(
    agent: &ureq::Agent,
    mut current: Url,
    policy: UrlPolicy<'_>,
    opts: FetchOptions<'_>,
    if_none_match: Option<&str>,
    cancel: &AtomicBool,
    writer: &mut W,
    on_progress: F,
) -> Result<ConditionalFetchResult, FetchError>
where
    W: Write,
    F: FnMut(u64, Option<u64>),
{
    let req_agent = ureq::Agent::new_with_config(agent.config().clone());
    let deadline = Instant::now() + opts.overall_timeout;
    let inm = if_none_match
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    for hop in 0..=MAX_REDIRECTS {
        if cancel.load(Ordering::Relaxed) {
            return Err(FetchError::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(FetchError::Transport("request timed out".into()));
        }
        let accept = opts.accept_for_host.and_then(|(accept_host, accept_val)| {
            (current.host_str() == Some(accept_host)).then(|| accept_val.to_owned())
        });
        let resp = call_get_cancellable(
            &req_agent,
            current.as_str(),
            accept,
            inm.clone(),
            cancel,
            deadline,
        )?;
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
            current = validate_redirect_hop(&current, loc, policy).map_err(FetchError::Policy)?;
            continue;
        }
        let etag = resp
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if status == 304 {
            return Ok(ConditionalFetchResult::NotModified { etag });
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
            && len > opts.max_bytes
        {
            return Err(FetchError::TooLarge(opts.max_bytes));
        }
        let reader = resp.into_body().into_reader();
        let bytes = stream_reader_cancellable(
            reader,
            writer,
            opts.max_bytes,
            content_len,
            cancel,
            deadline,
            on_progress,
            move || req_agent.shutdown(),
        )?;
        return Ok(ConditionalFetchResult::Modified { bytes, etag });
    }
    Err(FetchError::Policy("too many redirects".into()))
}

fn fetch_to_writer_with_url<W, F>(
    agent: &ureq::Agent,
    current: Url,
    policy: UrlPolicy<'_>,
    opts: FetchOptions<'_>,
    cancel: &AtomicBool,
    writer: &mut W,
    on_progress: F,
) -> Result<u64, FetchError>
where
    W: Write,
    F: FnMut(u64, Option<u64>),
{
    match fetch_to_writer_conditional_with_url(
        agent,
        current,
        policy,
        opts,
        None,
        cancel,
        writer,
        on_progress,
    )? {
        ConditionalFetchResult::Modified { bytes, .. } => Ok(bytes),
        ConditionalFetchResult::NotModified { .. } => Err(FetchError::HttpStatus(
            304,
            "unexpected 304 without If-None-Match".into(),
        )),
    }
}

/// Streams an HTTPS URL into `writer` with optional `If-None-Match` ETag revalidation,
/// enforcing allowlist, 5-hop redirect validation, dynamic `USER_AGENT`, byte cap, and rapid
/// cancellation.
#[allow(clippy::too_many_arguments)]
pub fn fetch_to_writer_conditional<W, F>(
    agent: &ureq::Agent,
    initial_url: &str,
    policy: UrlPolicy<'_>,
    opts: FetchOptions<'_>,
    if_none_match: Option<&str>,
    cancel: &AtomicBool,
    writer: &mut W,
    on_progress: F,
) -> Result<ConditionalFetchResult, FetchError>
where
    W: Write,
    F: FnMut(u64, Option<u64>),
{
    let current = validate_https_url(initial_url, policy).map_err(FetchError::Policy)?;
    fetch_to_writer_conditional_with_url(
        agent,
        current,
        policy,
        opts,
        if_none_match,
        cancel,
        writer,
        on_progress,
    )
}

/// Streams an HTTPS URL into `writer` while enforcing allowlist, 5-hop redirect validation,
/// dynamic `USER_AGENT`, byte cap, and rapid cancellation across both header wait and body reads.
pub fn fetch_to_writer<W, F>(
    agent: &ureq::Agent,
    initial_url: &str,
    policy: UrlPolicy<'_>,
    opts: FetchOptions<'_>,
    cancel: &AtomicBool,
    writer: &mut W,
    on_progress: F,
) -> Result<u64, FetchError>
where
    W: Write,
    F: FnMut(u64, Option<u64>),
{
    let current = validate_https_url(initial_url, policy).map_err(FetchError::Policy)?;
    fetch_to_writer_with_url(agent, current, policy, opts, cancel, writer, on_progress)
}

/// Opens a validated `https://` URL in the user's default browser without invoking `cmd.exe`
/// or any command shell (Win32 `ShellExecuteW` on Windows, `open` on macOS, `xdg-open` on Linux).
pub fn open_https_url(url: &Url) -> Result<(), String> {
    if url.scheme() != "https" {
        return Err("only HTTPS URLs may be opened in the browser".into());
    }
    let safe_url = url.as_str();
    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use std::ptr;

        const SW_SHOWNORMAL: i32 = 1;

        // SAFETY: Standard Win32 `shell32` `ShellExecuteW` ABI (nullable HWND, UTF-16 verb/target).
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::mpsc::channel;

    fn validate_redirect_chain(
        initial: &str,
        hops: &[&str],
        policy: UrlPolicy<'_>,
    ) -> Result<Url, String> {
        let mut current = validate_https_url(initial, policy)?;
        if hops.len() > MAX_REDIRECTS {
            return Err("too many redirects".into());
        }
        for loc in hops {
            current = validate_redirect_hop(&current, loc, policy)?;
        }
        Ok(current)
    }

    #[test]
    fn strict_https_allowlist_and_redirect_hops_for_raidbots_and_github() {
        // Dynamic User-Agent tracks CARGO_PKG_VERSION automatically.
        assert_eq!(
            USER_AGENT,
            format!("Nem-Sim-Coach/{}", env!("CARGO_PKG_VERSION"))
        );

        // Valid Raidbots HTTPS endpoints
        assert!(
            validate_https_url(RAIDBOTS_EQUIPPABLE_URL, UrlPolicy::StrictRaidbotsHttps).is_ok()
        );
        assert!(
            validate_https_url(
                RAIDBOTS_INSTANCES_URL,
                UrlPolicy::RaidbotsStatic(RAIDBOTS_INSTANCES_PATH)
            )
            .is_ok()
        );
        assert!(
            validate_https_url(
                "https://raidbots.com/simbot/report/abc1234567/data.json",
                UrlPolicy::StrictRaidbotsHttps
            )
            .is_ok()
        );

        // Zero-http:// guarantee across all Raidbots policies
        for bad_url in [
            "http://www.raidbots.com/static/data/live/instances.json",
            "http://www.raidbots.com/static/data/live/equippable-items.json",
            "http://raidbots.com/simbot/report/abc1234567/data.json",
            "http://downloads.simulationcraft.org/nightly/",
            "https://downloads.simulationcraft.org/nightly/",
            "https://www.simulationcraft.org/download.html",
            "https://evil.example.com/static/data/live/instances.json",
            "https://127.0.0.1/simbot/report/abc1234567/data.json",
            "https://user:pass@www.raidbots.com/static/data/live/instances.json",
            "https://www.raidbots.com:8443/static/data/live/instances.json",
            "https://www.raidbots.com/static/../secret.json",
        ] {
            assert!(validate_https_url(bad_url, UrlPolicy::StrictRaidbotsHttps).is_err());
            assert!(
                validate_https_url(bad_url, UrlPolicy::RaidbotsStatic(RAIDBOTS_INSTANCES_PATH))
                    .is_err()
            );
            assert!(validate_https_url(bad_url, UrlPolicy::RaidbotsReport("abc1234567")).is_err());
        }

        // Raidbots redirect hop endpoint pinning
        let report_url =
            Url::parse("https://www.raidbots.com/simbot/report/aBcDe1234567/data.json").unwrap();
        let report_policy = UrlPolicy::RaidbotsReport("aBcDe1234567");
        assert!(
            validate_redirect_hop(
                &report_url,
                "https://raidbots.com/simbot/report/aBcDe1234567/data.json",
                report_policy
            )
            .is_ok()
        );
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
            "https://www.raidbots.com/simbot/report/short/data.json",
            "https://www.raidbots.com/simbot/report/bad_id!12345/data.json",
        ] {
            assert!(validate_redirect_hop(&report_url, bad_loc, report_policy).is_err());
        }

        let inst_url = Url::parse(RAIDBOTS_INSTANCES_URL).unwrap();
        let inst_policy = UrlPolicy::RaidbotsStatic(RAIDBOTS_INSTANCES_PATH);
        assert!(
            validate_redirect_hop(
                &inst_url,
                "https://raidbots.com/static/data/live/instances.json",
                inst_policy
            )
            .is_ok()
        );
        assert!(validate_redirect_hop(&inst_url, RAIDBOTS_EQUIPPABLE_URL, inst_policy).is_err());

        // GitHub Releases allowlist & 5-hop redirect cap
        let gh_api = "https://api.github.com/repos/Nemreaper/Nem-Sim-Coach/releases/latest";
        assert!(validate_https_url(gh_api, UrlPolicy::GitHubReleases).is_ok());
        assert!(
            validate_https_url(
                "https://github.com/Nemreaper/Nem-Sim-Coach/releases/tag/v0.5.0",
                UrlPolicy::GitHubReleases
            )
            .is_ok()
        );
        for bad_gh in [
            "http://api.github.com/repos/Nemreaper/Nem-Sim-Coach/releases/latest",
            "https://objects.githubusercontent.com/some/file.zip",
            "https://evil.example/releases/latest",
            "https://user:pass@api.github.com/repos/Nemreaper/Nem-Sim-Coach/releases/latest",
            "https://api.github.com:8443/repos/Nemreaper/Nem-Sim-Coach/releases/latest",
            "https://127.0.0.1/releases/latest",
            "https://[::1]/releases/latest",
            "https://github.com/Nemreaper/../evil",
            "https://github.com/Nemreaper/%2e%2e/evil",
            "https://github.com/Nemreaper/Nem-Sim-Coach\\evil",
            "https://github.com/Nemreaper/Nem-Sim-Coach%00",
        ] {
            assert!(validate_https_url(bad_gh, UrlPolicy::GitHubReleases).is_err());
        }
        assert!(
            validate_redirect_chain(
                gh_api,
                &[
                    "https://github.com/1",
                    "https://github.com/2",
                    "https://github.com/3",
                    "https://github.com/4",
                    "https://github.com/5",
                ],
                UrlPolicy::GitHubReleases,
            )
            .is_ok()
        );
        assert!(
            validate_redirect_chain(
                gh_api,
                &[
                    "https://github.com/1",
                    "https://github.com/2",
                    "https://github.com/3",
                    "https://github.com/4",
                    "https://github.com/5",
                    "https://github.com/6",
                ],
                UrlPolicy::GitHubReleases,
            )
            .is_err()
        );

        // Native URL opener rejects non-HTTPS URLs defensively.
        let http_url = Url::parse("http://example.com").unwrap();
        assert!(open_https_url(&http_url).is_err());
    }

    #[test]
    fn f1_build_http_agent_succeeds_after_4s_header_delay_and_sends_dynamic_user_agent() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (req_tx, req_rx) = channel::<String>();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 2048];
            let n = stream.read(&mut req_buf).unwrap_or(0);
            let _ = req_tx.send(String::from_utf8_lossy(&req_buf[..n]).into_owned());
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

        let agent = build_default_http_agent();
        let url = Url::parse(&format!("http://{addr}/slow-headers")).unwrap();
        let cancel = AtomicBool::new(false);
        let mut out = Vec::new();
        let n = fetch_to_writer_with_url(
            &agent,
            url,
            UrlPolicy::StrictRaidbotsHttps,
            FetchOptions::raidbots(1024),
            &cancel,
            &mut out,
            |_, _| {},
        )
        .expect("4s response-header delay must succeed under build_default_http_agent()");
        assert_eq!(n, 11);
        assert_eq!(out, b"{\"ok\":true}");

        let raw_req = req_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let expected_ua = format!("User-Agent: {USER_AGENT}");
        assert!(
            raw_req
                .lines()
                .any(|l| l.eq_ignore_ascii_case(&expected_ua)),
            "outgoing request must carry dynamic '{expected_ua}', got:\n{raw_req}"
        );
        let _ = server.join();
    }

    #[test]
    fn f4a_fetch_to_writer_cancels_stalled_body_under_500ms_when_peer_ignores_fin() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (release_tx, release_rx) = channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 1024];
            let _ = stream.read(&mut req_buf);
            let resp =
                "HTTP/1.1 200 OK\r\nContent-Length: 4096\r\nConnection: close\r\n\r\npartial";
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            // Explicitly ignore TCP FIN: keep socket open and never close until released after
            // the client has already returned Cancelled.
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
            drop(stream);
        });

        let agent = build_default_http_agent();
        let url = Url::parse(&format!("http://{addr}/stalled-body")).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let (got_partial_tx, got_partial_rx) = channel::<()>();
        let (cancel_at_tx, cancel_at_rx) = channel::<Instant>();
        let cancel_trigger = cancel.clone();
        let canceller = std::thread::spawn(move || {
            let _ = got_partial_rx.recv_timeout(Duration::from_secs(2));
            let _ = cancel_at_tx.send(Instant::now());
            cancel_trigger.store(true, Ordering::Relaxed);
        });

        let mut sent_signal = false;
        let mut out = Vec::new();
        let err = fetch_to_writer_with_url(
            &agent,
            url,
            UrlPolicy::StrictRaidbotsHttps,
            FetchOptions::raidbots(8192),
            &cancel,
            &mut out,
            |done, _| {
                if done > 0 && !sent_signal {
                    sent_signal = true;
                    let _ = got_partial_tx.send(());
                }
            },
        )
        .unwrap_err();
        let returned_at = Instant::now();
        let cancel_at = cancel_at_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let cancel_latency = returned_at.saturating_duration_since(cancel_at);

        let _ = release_tx.send(());
        let _ = canceller.join();
        let _ = server.join();

        assert!(matches!(err, FetchError::Cancelled));
        assert!(
            cancel_latency < Duration::from_millis(450),
            "body-stall cancel must return near 100 ms even when peer ignores FIN, took {cancel_latency:?}"
        );
    }

    #[test]
    fn f1_fetch_to_writer_cancels_stalled_headers_under_500ms_when_peer_ignores_fin() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (accepted_tx, accepted_rx) = channel::<()>();
        let (release_tx, release_rx) = channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 1024];
            let _ = stream.read(&mut req_buf);
            let _ = accepted_tx.send(());
            // Never send headers and ignore FIN until released after client returns.
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
            drop(stream);
        });

        let agent = build_default_http_agent();
        let url = Url::parse(&format!("http://{addr}/stalled-headers")).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let (cancel_at_tx, cancel_at_rx) = channel::<Instant>();
        let cancel_trigger = cancel.clone();
        let canceller = std::thread::spawn(move || {
            let _ = accepted_rx.recv_timeout(Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(50));
            let _ = cancel_at_tx.send(Instant::now());
            cancel_trigger.store(true, Ordering::Relaxed);
        });

        let mut out = Vec::new();
        let err = fetch_to_writer_with_url(
            &agent,
            url,
            UrlPolicy::StrictRaidbotsHttps,
            FetchOptions::raidbots(8192),
            &cancel,
            &mut out,
            |_, _| {},
        )
        .unwrap_err();
        let returned_at = Instant::now();
        let cancel_at = cancel_at_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let cancel_latency = returned_at.saturating_duration_since(cancel_at);

        let _ = release_tx.send(());
        let _ = canceller.join();
        let _ = server.join();

        assert!(matches!(err, FetchError::Cancelled));
        assert!(
            cancel_latency < Duration::from_millis(450),
            "header-stall cancel must return near 100 ms even when peer ignores FIN, took {cancel_latency:?}"
        );
    }

    #[test]
    fn f1_metadata_agent_enforces_2s_header_stall_timeout() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (release_tx, release_rx) = channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 1024];
            let _ = stream.read(&mut req_buf);
            let _ = release_rx.recv_timeout(Duration::from_secs(6));
            drop(stream);
        });

        let agent = build_metadata_http_agent();
        let url = Url::parse(&format!("http://{addr}/updater-stall")).unwrap();
        let cancel = AtomicBool::new(false);
        let opts = FetchOptions {
            max_bytes: 1024,
            overall_timeout: Duration::from_secs(15),
            accept_for_host: None,
        };
        let t0 = Instant::now();
        let mut out = Vec::new();
        let err = fetch_to_writer_with_url(
            &agent,
            url,
            UrlPolicy::GitHubReleases,
            opts,
            &cancel,
            &mut out,
            |_, _| {},
        )
        .unwrap_err();
        let elapsed = t0.elapsed();
        let _ = release_tx.send(());
        let _ = server.join();

        assert!(
            matches!(err, FetchError::Transport(_)),
            "expected transport timeout error, got {err:?}"
        );
        assert!(
            elapsed < Duration::from_secs(4),
            "metadata agent must time out stalled headers at ~2.0 s (not 15 s), took {elapsed:?}"
        );
    }

    #[test]
    fn f3a_production_redirect_loop_rejects_disallowed_ssrf_and_downgrade_redirects() {
        for (location, policy) in [
            ("/evil", UrlPolicy::RaidbotsStatic(RAIDBOTS_INSTANCES_PATH)),
            (
                "http://www.raidbots.com/static/data/live/instances.json",
                UrlPolicy::RaidbotsStatic(RAIDBOTS_INSTANCES_PATH),
            ),
            (
                "https://evil.example.com/static/data/live/instances.json",
                UrlPolicy::RaidbotsStatic(RAIDBOTS_INSTANCES_PATH),
            ),
            (
                "http://127.0.0.1/releases/latest",
                UrlPolicy::GitHubReleases,
            ),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let loc = location.to_string();
            let server = std::thread::spawn(move || {
                // Handle initial 302 request and (if a buggy client followed `/evil`) a second
                // 200 OK request so bypassing redirect validation would return Ok instead of Err.
                for i in 0..2 {
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    let mut req_buf = [0u8; 1024];
                    let _ = stream.read(&mut req_buf);
                    if i == 0 {
                        let resp = format!(
                            "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                        let _ = listener.set_nonblocking(true);
                        std::thread::sleep(Duration::from_millis(50));
                    } else {
                        let resp =
                            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK";
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                }
            });

            let agent = build_metadata_http_agent();
            let url = Url::parse(&format!("http://{addr}/start")).unwrap();
            let cancel = AtomicBool::new(false);
            let mut out = Vec::new();
            let err = fetch_to_writer_with_url(
                &agent,
                url,
                policy,
                FetchOptions::raidbots(1024),
                &cancel,
                &mut out,
                |_, _| {},
            )
            .unwrap_err();
            let _ = server.join();
            assert!(
                matches!(err, FetchError::Policy(_)),
                "redirect to '{location}' must fail with FetchError::Policy, got {err:?}"
            );
        }
    }

    #[test]
    fn b1_stream_writer_storage_full_and_cap_return_clean_errors() {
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
        let mut writer = StorageFullWriter {
            limit: 32,
            written: 0,
        };
        let err = stream_reader_cancellable(
            io::Cursor::new(vec![b'x'; 128]),
            &mut writer,
            1024,
            Some(128),
            &cancel,
            Instant::now() + Duration::from_secs(5),
            |_, _| {},
            || {},
        )
        .unwrap_err();
        assert!(matches!(err, FetchError::Io(ref s) if s.contains("simulated disk full")));

        let mut cap_out = Vec::new();
        let err2 = stream_reader_cancellable(
            io::Cursor::new(b"0123456789abcdef".to_vec()),
            &mut cap_out,
            8,
            None,
            &cancel,
            Instant::now() + Duration::from_secs(5),
            |_, _| {},
            || {},
        )
        .unwrap_err();
        assert!(matches!(err2, FetchError::TooLarge(8)));
    }

    #[test]
    fn raidbots_bonuses_static_policy_allows_exact_https_and_rejects_mismatches() {
        assert!(is_allowed_raidbots_path(RAIDBOTS_BONUSES_PATH));
        assert!(
            validate_https_url(
                RAIDBOTS_BONUSES_URL,
                UrlPolicy::RaidbotsStatic(RAIDBOTS_BONUSES_PATH),
            )
            .is_ok()
        );
        assert!(validate_https_url(RAIDBOTS_BONUSES_URL, UrlPolicy::StrictRaidbotsHttps).is_ok());
        assert!(
            validate_https_url(
                RAIDBOTS_BONUSES_URL,
                UrlPolicy::RaidbotsStatic(RAIDBOTS_INSTANCES_PATH),
            )
            .is_err()
        );
        assert!(
            validate_https_url(
                "http://www.raidbots.com/static/data/live/bonuses.json",
                UrlPolicy::RaidbotsStatic(RAIDBOTS_BONUSES_PATH),
            )
            .is_err()
        );
        assert!(
            validate_https_url(
                "https://www.raidbots.com/static/data/live/bonuses.json?v=1",
                UrlPolicy::RaidbotsStatic(RAIDBOTS_BONUSES_PATH),
            )
            .is_err()
        );
    }

    #[test]
    fn r7_and_r11_https_url_policies_enforce_exact_endpoints_and_reject_html_routes() {
        // R7 Raidbots static endpoints
        for (url, path) in [
            (
                engine::raidbots_cdn::RAIDBOTS_TALENTS_URL,
                RAIDBOTS_TALENTS_PATH,
            ),
            (
                engine::raidbots_cdn::RAIDBOTS_EQUIPPABLE_FULL_URL,
                RAIDBOTS_EQUIPPABLE_FULL_PATH,
            ),
            (
                engine::raidbots_cdn::RAIDBOTS_ENCHANTMENTS_URL,
                RAIDBOTS_ENCHANTMENTS_PATH,
            ),
            (RAIDBOTS_BONUSES_URL, RAIDBOTS_BONUSES_PATH),
        ] {
            assert!(validate_https_url(url, UrlPolicy::RaidbotsStatic(path)).is_ok());
            assert!(validate_https_url(url, UrlPolicy::StrictRaidbotsHttps).is_ok());
        }

        // R7 Wago builds endpoint
        assert!(validate_https_url(WAGO_BUILDS_URL, UrlPolicy::WagoBuilds).is_ok());
        for bad_wago in [
            "http://wago.tools/api/builds",
            "https://wago.tools/db2",
            "https://wago.tools/api/builds?product=wow",
            "https://evil.example/api/builds",
        ] {
            assert!(
                validate_https_url(bad_wago, UrlPolicy::WagoBuilds).is_err(),
                "expected Wago policy to reject '{bad_wago}'"
            );
        }

        // R11 Bloodmallet real JSON endpoint vs deprecated HTML .json route
        for ok_bm in [
            "https://bloodmallet.com/chart/get/trinkets/castingpatchwerk/rogue/subtlety",
            "https://bloodmallet.com/chart/get/races/castingpatchwerk/rogue/subtlety",
            "https://bloodmallet.com/chart/get/secondary_distributions/castingpatchwerk/hunter/beast_mastery",
        ] {
            assert!(
                validate_https_url(ok_bm, UrlPolicy::BloodmalletChart).is_ok(),
                "expected Bloodmallet policy to allow '{ok_bm}'"
            );
        }
        for bad_bm in [
            // Deprecated HTML route (must never be allowed!)
            "https://bloodmallet.com/chart/rogue/subtlety/trinkets/castingpatchwerk.json",
            "http://bloodmallet.com/chart/get/trinkets/castingpatchwerk/rogue/subtlety",
            "https://bloodmallet.com/chart/get/unknown_chart/castingpatchwerk/rogue/subtlety",
            "https://bloodmallet.com/chart/get/trinkets/castingpatchwerk/rogue/subtlety?x=1",
            "https://bloodmallet.com/chart/get/trinkets/castingpatchwerk/rogue",
            "https://evil.example/chart/get/trinkets/castingpatchwerk/rogue/subtlety",
        ] {
            assert!(
                validate_https_url(bad_bm, UrlPolicy::BloodmalletChart).is_err(),
                "expected Bloodmallet policy to reject '{bad_bm}'"
            );
        }
    }
}
