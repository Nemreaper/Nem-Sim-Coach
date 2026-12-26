//! Non-blocking HTTPS update notifier for Nem Sim Coach.
//!
//! Uses `crate::net_http` for pure-Rust TLS (`ureq` + `rustls`/`ring` + WebPKI roots),
//! 5-hop GitHub Releases redirect validation, dynamic package-version User-Agent, rapid
//! shutdown-based cancellation, and Defender-safe native URL opening.
use crate::app_state::{JobEvent, JobHandle, JobSlot};
use crate::net_http::{
    FetchError, FetchOptions, UrlPolicy, build_metadata_http_agent, fetch_to_writer,
    open_https_url, validate_https_url,
};
use crate::self_update::{
    self, DownloadProgress, InstallCapability, RealFileOps, ReleaseAsset, SelfUpdateConfig,
    SelfUpdateError, StagedUpdate, TargetPlatform, UreqTransport,
};
use serde::Deserialize;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;
use url::Url;

/// Verbatim microcopy for update notifications, manual checks, and in-app self-updates.
pub mod copy {
    use super::SemVer;

    pub const BTN_CHECK_FOR_UPDATES: &str = "Check for updates";
    pub const STATUS_CHECKING: &str = "Checking for updates…";
    pub const STATUS_VERIFYING: &str = "Verifying SHA-256 checksum…";
    pub const STATUS_INSTALLING: &str = "Installing update and restarting…";
    pub const LINK_RELEASE_NOTES: &str = "Release notes";
    pub const BTN_DOWNLOAD_UPDATE: &str = "Download update";
    pub const BTN_DOWNLOAD_GITHUB: &str = "Download on GitHub";
    pub const BTN_CLOSE_AND_INSTALL: &str = "Close & Install Now";
    pub const BTN_LATER: &str = "Later";
    pub const BTN_CANCEL: &str = "Cancel";
    pub const BTN_RETRY: &str = "Retry";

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

    pub fn ready_to_install(tag: &str) -> String {
        format!(
            "Version {tag} is downloaded and verified (SHA-256). Close and restart {} to install?",
            crate::APP_NAME
        )
    }
}

pub const REPO_NAME: &str = "Nem-Sim-Coach";
pub const WINDOWS_ZIP_PATTERN: &str = "Nem-Sim-Coach-v{version}-windows-x64.zip";
pub const MACOS_ZIP_PATTERN: &str = "Nem-Sim-Coach-v{version}-macos-universal.zip";
pub const WINDOWS_PRIMARY_EXE: &str = "NemSimCoach.exe";
pub const WINDOWS_COMPANION_EXES: &[&str] = &["simcoach.exe"];
pub const MACOS_APP_BUNDLE: &str = "Nem Sim Coach.app";
pub const MACOS_PRIMARY_EXE: &str = "NemSimCoach";

pub const GITHUB_RELEASES_LATEST_API: &str =
    "https://api.github.com/repos/Nemreaper/Nem-Sim-Coach/releases/latest";
pub const GITHUB_RELEASES_FALLBACK_URL: &str =
    "https://github.com/Nemreaper/Nem-Sim-Coach/releases/latest";
pub const GITHUB_ACCEPT_HEADER: &str = "application/vnd.github+json";

pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
pub const UPDATER_METADATA_TIMEOUT: Duration = Duration::from_secs(15);

/// Builds the relaunch CLI arguments for `Nem-Sim-Coach`, preserving absolutized `--root <path>`
/// when explicitly supplied and never forwarding `--shot`.
pub fn build_relaunch_args(root_arg: Option<&Path>) -> Vec<String> {
    let Some(root) = root_arg.filter(|p| !p.as_os_str().is_empty()) else {
        return Vec::new();
    };
    let abs = self_update::absolutize_cli_path(root);
    vec!["--root".to_string(), abs.to_string_lossy().into_owned()]
}

/// Builds the canonical `SelfUpdateConfig` for `Nem-Sim-Coach`.
///
/// `data_dir` MUST be the app's resolved runtime `app_data` directory (`WorkspaceState.app_data`),
/// NOT the simming `--root` workspace directory.
pub fn build_self_update_config(data_dir: PathBuf, root_arg: Option<&Path>) -> SelfUpdateConfig {
    SelfUpdateConfig {
        repo_name: REPO_NAME,
        app_display_name: crate::APP_NAME,
        windows_zip_pattern: WINDOWS_ZIP_PATTERN,
        macos_zip_pattern: MACOS_ZIP_PATTERN,
        windows_primary_exe: WINDOWS_PRIMARY_EXE,
        windows_companion_exes: WINDOWS_COMPANION_EXES,
        macos_app_bundle: MACOS_APP_BUNDLE,
        macos_primary_exe: MACOS_PRIMARY_EXE,
        data_dir,
        user_agent: format!("{REPO_NAME}/{}", current_app_version()),
        relaunch_args: build_relaunch_args(root_arg),
    }
}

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
    pub assets: Vec<ReleaseAsset>,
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
    assets: Vec<ReleaseAsset>,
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
        assets: payload.assets,
    }))
}

/// Validates that a URL is strictly a safe `Nemreaper/Nem-Sim-Coach` GitHub Releases page URL.
pub fn is_safe_release_notes_url(raw: &str) -> bool {
    if !raw.starts_with("https://github.com/Nemreaper/Nem-Sim-Coach/releases/") {
        return false;
    }
    let Ok(url) = validate_https_url(raw, UrlPolicy::GitHubReleases) else {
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
    let url = Url::parse(safe_url).map_err(|e| e.to_string())?;
    open_https_url(&url)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateErrorKind {
    Check,
    DownloadOrInstall,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum UpdatePhase {
    #[default]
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
        progress: DownloadProgress,
    },
    Verifying {
        release: ReleaseInfo,
    },
    ReadyToInstall {
        release: ReleaseInfo,
        staged: StagedUpdate,
    },
    Installing {
        release: ReleaseInfo,
    },
    Error {
        message: String,
        details: Option<String>,
        kind: UpdateErrorKind,
        retryable: bool,
    },
}

pub enum UpdaterMsg {
    CheckUpToDate { manual: bool },
    CheckFound { release: ReleaseInfo, manual: bool },
    CheckFailed { manual: bool, details: String },
    DownloadProgress(DownloadProgress),
    DownloadVerifying,
    DownloadReady(StagedUpdate),
    DownloadFailed(SelfUpdateError),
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

impl JobHandle for UpdaterJobHandle {
    type Msg = UpdaterMsg;
    fn rx(&self) -> &Receiver<UpdaterMsg> {
        &self.rx
    }
    fn cancel_handle(&mut self) {
        UpdaterJobHandle::cancel(self);
    }
}

/// Spawns a non-blocking HTTPS check against GitHub `releases/latest`.
pub fn start_update_check(manual: bool, ctx: eframe::egui::Context) -> UpdaterJobHandle {
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    std::thread::spawn(move || {
        let agent = build_metadata_http_agent();
        let mut bytes = Vec::new();
        let opts = FetchOptions {
            max_bytes: MAX_MANIFEST_BYTES,
            overall_timeout: UPDATER_METADATA_TIMEOUT,
            accept_for_host: Some(("api.github.com", GITHUB_ACCEPT_HEADER)),
        };
        match fetch_to_writer(
            &agent,
            GITHUB_RELEASES_LATEST_API,
            UrlPolicy::GitHubReleases,
            opts,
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

/// Spawns a non-blocking HTTPS download + SHA-256 verification + ZIP pre-validation job.
pub fn start_update_download(
    config: SelfUpdateConfig,
    release: ReleaseInfo,
    ctx: eframe::egui::Context,
) -> UpdaterJobHandle {
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    let version = release.version.to_string();
    let assets = release.assets;
    std::thread::spawn(move || {
        let exe_path = match std::env::current_exe() {
            Ok(p) => p,
            Err(e) => {
                let _ = tx.send(UpdaterMsg::DownloadFailed(SelfUpdateError::SwapFailed(
                    format!("unable to locate current executable: {e}"),
                )));
                ctx.request_repaint();
                return;
            }
        };
        let transport = UreqTransport::new(config.user_agent.clone());
        let files = RealFileOps;
        let tx_prog = tx.clone();
        let ctx_prog = ctx.clone();
        let tx_ver = tx.clone();
        let ctx_ver = ctx.clone();
        let res = self_update::download_and_stage_with(
            &config,
            TargetPlatform::current(),
            &version,
            &assets,
            &exe_path,
            std::process::id(),
            &transport,
            &files,
            &c,
            move |progress| {
                let _ = tx_prog.send(UpdaterMsg::DownloadProgress(progress));
                ctx_prog.request_repaint();
            },
            move || {
                let _ = tx_ver.send(UpdaterMsg::DownloadVerifying);
                ctx_ver.request_repaint();
            },
        );
        match res {
            Ok(staged) => {
                let _ = tx.send(UpdaterMsg::DownloadReady(staged));
            }
            Err(SelfUpdateError::Cancelled) => {
                let _ = tx.send(UpdaterMsg::Cancelled);
            }
            Err(err) => {
                let _ = tx.send(UpdaterMsg::DownloadFailed(err));
            }
        }
        ctx.request_repaint();
    });
    UpdaterJobHandle { rx, cancel }
}

/// UI-facing controller for background update checks, in-app downloads, snooze state, and drawer visibility.
pub struct UpdaterController {
    pub phase: UpdatePhase,
    pub drawer_open: bool,
    pub snoozed_version: Option<SemVer>,
    pub last_known_release: Option<ReleaseInfo>,
    pub capability: InstallCapability,
    pub cancelling: bool,
    job: JobSlot<UpdaterJobHandle>,
}

impl Default for UpdaterController {
    fn default() -> Self {
        Self {
            phase: UpdatePhase::Idle,
            drawer_open: false,
            snoozed_version: None,
            last_known_release: None,
            capability: InstallCapability::Supported,
            cancelling: false,
            job: JobSlot::default(),
        }
    }
}

impl Drop for UpdaterController {
    fn drop(&mut self) {
        self.job.shutdown();
    }
}

impl UpdaterController {
    pub fn is_busy(&self) -> bool {
        self.cancelling
            || matches!(
                self.phase,
                UpdatePhase::Checking { .. }
                    | UpdatePhase::Downloading { .. }
                    | UpdatePhase::Verifying { .. }
                    | UpdatePhase::Installing { .. }
            )
    }

    pub fn start_check(&mut self, manual: bool, ctx: &eframe::egui::Context) {
        if self.is_busy() {
            return;
        }
        if manual {
            self.snoozed_version = None;
        }
        self.cancelling = false;
        self.phase = UpdatePhase::Checking { manual };
        self.job.set(start_update_check(manual, ctx.clone()));
    }

    pub fn start_download(&mut self, config: SelfUpdateConfig, ctx: &eframe::egui::Context) {
        if self.is_busy() || !matches!(self.capability, InstallCapability::Supported) {
            return;
        }
        let release = match &self.phase {
            UpdatePhase::Available(r) => r.clone(),
            _ => match &self.last_known_release {
                Some(r) => r.clone(),
                None => return,
            },
        };
        self.cancelling = false;
        self.drawer_open = true;
        self.phase = UpdatePhase::Downloading {
            release: release.clone(),
            progress: DownloadProgress {
                downloaded_bytes: 0,
                total_bytes: None,
            },
        };
        self.job
            .set(start_update_download(config, release, ctx.clone()));
    }

    /// Signals cancellation to the active download worker while retaining the job handle and
    /// `cancelling` state until the worker reports `Cancelled` (or disconnects), preventing a new
    /// download from racing with the old worker's staging-directory cleanup.
    pub fn cancel_download(&mut self) {
        if self.job.is_active() {
            self.cancelling = true;
            self.job.signal_cancel();
        } else {
            self.cancelling = false;
            if let Some(rel) = self.last_known_release.clone() {
                self.phase = UpdatePhase::Available(rel);
            } else {
                self.phase = UpdatePhase::Idle;
            }
        }
    }

    pub fn defer_install(&mut self) {
        self.drawer_open = false;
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
            UpdatePhase::Available(r)
            | UpdatePhase::Downloading { release: r, .. }
            | UpdatePhase::Verifying { release: r }
            | UpdatePhase::ReadyToInstall { release: r, .. }
            | UpdatePhase::Installing { release: r } => Some(r.version),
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
            UpdatePhase::Downloading { release, .. }
            | UpdatePhase::Verifying { release }
            | UpdatePhase::ReadyToInstall { release, .. }
            | UpdatePhase::Installing { release } => Some(copy::top_bar_pill(release.version)),
            _ => None,
        }
    }

    /// Polls background update check and download messages via [`JobSlot`].
    pub fn poll(&mut self) {
        let mut job = std::mem::take(&mut self.job);
        job.poll_with(|ev| match ev {
            JobEvent::Msg(UpdaterMsg::CheckUpToDate { manual }) => {
                if manual {
                    self.phase = UpdatePhase::UpToDate {
                        version: current_app_version().to_string(),
                    };
                } else {
                    self.phase = UpdatePhase::Idle;
                }
                true
            }
            JobEvent::Msg(UpdaterMsg::CheckFound { release, manual }) => {
                self.last_known_release = Some(release.clone());
                let snoozed = self.snoozed_version == Some(release.version);
                self.phase = UpdatePhase::Available(release);
                if manual {
                    self.snoozed_version = None;
                    self.drawer_open = true;
                } else if snoozed {
                    self.drawer_open = false;
                }
                true
            }
            JobEvent::Msg(UpdaterMsg::CheckFailed { manual, details }) => {
                self.cancelling = false;
                if manual {
                    self.phase = UpdatePhase::Error {
                        message: copy::ERR_CHECK_FAILED.into(),
                        details: Some(details),
                        kind: UpdateErrorKind::Check,
                        retryable: true,
                    };
                    self.drawer_open = true;
                } else {
                    self.phase = UpdatePhase::Idle;
                }
                true
            }
            JobEvent::Msg(UpdaterMsg::DownloadProgress(progress)) => {
                if !self.cancelling
                    && let UpdatePhase::Downloading { release, .. } = &self.phase
                {
                    self.phase = UpdatePhase::Downloading {
                        release: release.clone(),
                        progress,
                    };
                }
                false
            }
            JobEvent::Msg(UpdaterMsg::DownloadVerifying) => {
                if !self.cancelling
                    && let UpdatePhase::Downloading { release, .. } = &self.phase
                {
                    self.phase = UpdatePhase::Verifying {
                        release: release.clone(),
                    };
                }
                false
            }
            JobEvent::Msg(UpdaterMsg::DownloadReady(staged)) => {
                self.cancelling = false;
                let release = match &self.phase {
                    UpdatePhase::Downloading { release, .. }
                    | UpdatePhase::Verifying { release } => Some(release.clone()),
                    _ => self.last_known_release.clone(),
                };
                if let Some(release) = release {
                    self.phase = UpdatePhase::ReadyToInstall { release, staged };
                    self.drawer_open = true;
                }
                true
            }
            JobEvent::Msg(UpdaterMsg::DownloadFailed(err)) => {
                self.cancelling = false;
                self.phase = UpdatePhase::Error {
                    message: err.user_message(),
                    details: Some(format!("{err:?}")),
                    kind: UpdateErrorKind::DownloadOrInstall,
                    retryable: err.is_retryable(),
                };
                self.drawer_open = true;
                true
            }
            JobEvent::Msg(UpdaterMsg::Cancelled) => {
                self.cancelling = false;
                if matches!(
                    self.phase,
                    UpdatePhase::Downloading { .. } | UpdatePhase::Verifying { .. }
                ) && let Some(rel) = self.last_known_release.clone()
                {
                    self.phase = UpdatePhase::Available(rel);
                } else {
                    self.phase = UpdatePhase::Idle;
                }
                true
            }
            JobEvent::Disconnected => {
                let was_cancelling = self.cancelling;
                self.cancelling = false;
                match self.phase {
                    UpdatePhase::Checking { manual } => {
                        if manual {
                            self.phase = UpdatePhase::Error {
                                message: copy::ERR_CHECK_FAILED.into(),
                                details: Some(
                                    "update check worker disconnected unexpectedly".into(),
                                ),
                                kind: UpdateErrorKind::Check,
                                retryable: true,
                            };
                            self.drawer_open = true;
                        } else {
                            self.phase = UpdatePhase::Idle;
                        }
                    }
                    UpdatePhase::Downloading { .. } | UpdatePhase::Verifying { .. } => {
                        if was_cancelling && let Some(rel) = self.last_known_release.clone() {
                            self.phase = UpdatePhase::Available(rel);
                        } else {
                            self.phase = UpdatePhase::Error {
                                message: "Update download stopped unexpectedly. Try again or use Download on GitHub.".into(),
                                details: Some("update download worker disconnected unexpectedly".into()),
                                kind: UpdateErrorKind::DownloadOrInstall,
                                retryable: true,
                            };
                            self.drawer_open = true;
                        }
                    }
                    _ => {}
                }
                true
            }
        });
        self.job = job;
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

        assert_eq!(parse_github_release(valid_json, "0.5.0").unwrap(), None);
        assert_eq!(parse_github_release(valid_json, "0.6.0").unwrap(), None);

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
            assets: Vec::new(),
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
    fn b1_parse_github_release_handles_empty_truncated_invalid_utf8_missing_tag_and_overflow_semver()
     {
        assert!(parse_github_release(b"", "0.7.0").is_err());
        assert!(parse_github_release(b"{\"tag_name\":\"v0.8.0\"", "0.7.0").is_err());
        assert!(parse_github_release(&[0xFF, 0xFE, 0x00], "0.7.0").is_err());
        assert!(parse_github_release(b"{}", "0.7.0").is_err());
        assert_eq!(
            parse_github_release(b"{\"tag_name\":\"v99999999999999999999.0.0\"}", "0.7.0").unwrap(),
            None
        );
    }

    #[test]
    fn b1_updater_controller_poll_handles_manual_vs_silent_failure_and_disconnect() {
        let mut ctrl = UpdaterController::default();
        let (tx, rx) = channel();
        ctrl.phase = UpdatePhase::Checking { manual: false };
        ctrl.job.set(UpdaterJobHandle {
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

        let (tx2, rx2) = channel();
        ctrl.phase = UpdatePhase::Checking { manual: true };
        ctrl.job.set(UpdaterJobHandle {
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

        let (tx3, rx3) = channel::<UpdaterMsg>();
        drop(tx3);
        ctrl.phase = UpdatePhase::Checking { manual: true };
        ctrl.job.set(UpdaterJobHandle {
            rx: rx3,
            cancel: Arc::new(AtomicBool::new(false)),
        });
        ctrl.poll();
        assert!(matches!(ctrl.phase, UpdatePhase::Error { .. }));
        assert!(!ctrl.job.is_active());
    }

    #[test]
    fn t03_self_update_config_companion_assets_and_absolutized_relaunch_args() {
        let app_data = PathBuf::from("app_data_dir");
        let cfg = build_self_update_config(app_data.clone(), Some(Path::new("relative_sim_root")));
        assert_eq!(cfg.repo_name, "Nem-Sim-Coach");
        assert_eq!(cfg.app_display_name, "Nem Sim Coach");
        assert_eq!(
            cfg.windows_zip_pattern,
            "Nem-Sim-Coach-v{version}-windows-x64.zip"
        );
        assert_eq!(
            cfg.macos_zip_pattern,
            "Nem-Sim-Coach-v{version}-macos-universal.zip"
        );
        assert_eq!(cfg.windows_primary_exe, "NemSimCoach.exe");
        assert_eq!(cfg.windows_companion_exes, &["simcoach.exe"]);
        assert_eq!(cfg.macos_app_bundle, "Nem Sim Coach.app");
        assert_eq!(cfg.macos_primary_exe, "NemSimCoach");
        assert_eq!(cfg.data_dir, app_data);
        assert_eq!(
            cfg.user_agent,
            format!("Nem-Sim-Coach/{}", current_app_version())
        );

        // Relaunch preserves absolutized --root and never includes --shot.
        assert_eq!(cfg.relaunch_args.len(), 2);
        assert_eq!(cfg.relaunch_args[0], "--root");
        let relaunch_path = PathBuf::from(&cfg.relaunch_args[1]);
        assert!(
            relaunch_path.is_absolute(),
            "relative --root must be absolutized for relaunch: {relaunch_path:?}"
        );
        assert!(relaunch_path.ends_with("relative_sim_root"));
        assert!(!cfg.relaunch_args.iter().any(|a| a == "--shot"));

        let no_root_cfg = build_self_update_config(app_data, None);
        assert!(no_root_cfg.relaunch_args.is_empty());

        // Release metadata deserializes assets (incl. optional sha256 digest).
        let json = br#"{
            "tag_name": "v0.8.0",
            "draft": false,
            "prerelease": false,
            "body": "In-app self-updater",
            "assets": [
                {
                    "name": "Nem-Sim-Coach-v0.8.0-windows-x64.zip",
                    "browser_download_url": "https://github.com/Nemreaper/Nem-Sim-Coach/releases/download/v0.8.0/Nem-Sim-Coach-v0.8.0-windows-x64.zip",
                    "size": 5242880,
                    "digest": "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                }
            ]
        }"#;
        let rel = parse_github_release(json, "0.7.4").unwrap().unwrap();
        assert_eq!(rel.assets.len(), 1);
        assert_eq!(rel.assets[0].name, "Nem-Sim-Coach-v0.8.0-windows-x64.zip");
        assert_eq!(rel.assets[0].size, 5_242_880);
        assert_eq!(
            rel.assets[0].digest.as_deref(),
            Some("sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
    }

    #[test]
    fn f2_rollback_failed_is_non_retryable_and_reports_all_restore_paths() {
        let release = ReleaseInfo {
            version: SemVer::parse_strict("0.8.0").unwrap(),
            tag: "v0.8.0".into(),
            summary: "Self-updater".into(),
            release_notes_url: "https://github.com/Nemreaper/Nem-Sim-Coach/releases/tag/v0.8.0"
                .into(),
            assets: Vec::new(),
        };
        let mut ctrl = UpdaterController::default();
        ctrl.phase = UpdatePhase::Downloading {
            release: release.clone(),
            progress: DownloadProgress {
                downloaded_bytes: 1024,
                total_bytes: Some(2048),
            },
        };
        ctrl.last_known_release = Some(release);
        let (tx, rx) = channel();
        ctrl.job.set(UpdaterJobHandle {
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
        });
        let err = SelfUpdateError::RollbackFailed {
            backup_path: PathBuf::from("C:/Apps/NemSimCoach.exe.old"),
            target_path: PathBuf::from("C:/Apps/NemSimCoach.exe"),
            cause: "locked".into(),
            additional_failures: vec![crate::self_update::UnrestoredBackup {
                backup_path: PathBuf::from("C:/Apps/simcoach.exe.old"),
                target_path: PathBuf::from("C:/Apps/simcoach.exe"),
                cause: "locked".into(),
            }],
        };
        assert!(!err.is_retryable());
        tx.send(UpdaterMsg::DownloadFailed(err)).unwrap();
        ctrl.poll();

        match &ctrl.phase {
            UpdatePhase::Error {
                message,
                kind,
                retryable,
                ..
            } => {
                assert_eq!(*kind, UpdateErrorKind::DownloadOrInstall);
                assert!(!retryable, "RollbackFailed must not be retryable");
                assert!(message.contains("NemSimCoach.exe.old"));
                assert!(message.contains("NemSimCoach.exe"));
                assert!(message.contains("simcoach.exe.old"));
                assert!(message.contains("simcoach.exe"));
                assert!(
                    !message.to_ascii_lowercase().contains("intact"),
                    "RollbackFailed must never claim previous version is intact: {message}"
                );
            }
            other => panic!("expected UpdatePhase::Error, got {other:?}"),
        }
    }

    #[test]
    fn f3_cancel_download_retains_handle_and_blocks_restart_until_cancelled() {
        let release = ReleaseInfo {
            version: SemVer::parse_strict("0.8.0").unwrap(),
            tag: "v0.8.0".into(),
            summary: "Self-updater".into(),
            release_notes_url: "https://github.com/Nemreaper/Nem-Sim-Coach/releases/tag/v0.8.0"
                .into(),
            assets: Vec::new(),
        };
        let mut ctrl = UpdaterController::default();
        ctrl.phase = UpdatePhase::Downloading {
            release: release.clone(),
            progress: DownloadProgress {
                downloaded_bytes: 512,
                total_bytes: Some(4096),
            },
        };
        ctrl.last_known_release = Some(release.clone());
        let (tx, rx) = channel();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        ctrl.job.set(UpdaterJobHandle {
            rx,
            cancel: cancel_flag.clone(),
        });

        // Cancelling must signal the worker while retaining the handle and busy/cancelling state.
        ctrl.cancel_download();
        assert!(cancel_flag.load(Ordering::Relaxed));
        assert!(ctrl.cancelling);
        assert!(ctrl.job.is_active());
        assert!(ctrl.is_busy());
        assert!(matches!(ctrl.phase, UpdatePhase::Downloading { .. }));

        // Starting another download while cancelling must be ignored.
        let ctx = eframe::egui::Context::default();
        let cfg = build_self_update_config(PathBuf::from("app_data"), None);
        ctrl.start_download(cfg, &ctx);
        assert!(ctrl.cancelling);
        assert!(ctrl.job.is_active());

        // Late progress messages while cancelling do not clear cancelling or drop the handle.
        tx.send(UpdaterMsg::DownloadProgress(DownloadProgress {
            downloaded_bytes: 1024,
            total_bytes: Some(4096),
        }))
        .unwrap();
        ctrl.poll();
        assert!(ctrl.cancelling);
        assert!(ctrl.job.is_active());

        // Once the worker acknowledges cancellation, the handle is released and phase returns to Available.
        tx.send(UpdaterMsg::Cancelled).unwrap();
        ctrl.poll();
        assert!(!ctrl.cancelling);
        assert!(!ctrl.job.is_active());
        assert!(!ctrl.is_busy());
        assert_eq!(ctrl.phase, UpdatePhase::Available(release));
    }
}
