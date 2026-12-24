//! Window state, the top bar, the right rail and page dispatch.
use crate::draw::*;
use crate::engine_mgr::{
    self, AppSettings, DataState, DetectedSimc, EngineJobHandle, EngineMsg, SimcJobHandle,
    SimcMsg, SimcState, StartupSimcOutcome, copy,
};
use crate::model::{self, CharData, Msg, ReloadHandle, RunData};
use crate::raidbots_import::{self, ImportJobHandle, ImportMsg};
use crate::sim_runner::{self, SimJobHandle, SimMsg, SimRequest};
use crate::sim_view::{
    self, DownloadProgress, ErrorKind, InlineError, SimProgress, SimUiState,
};
use crate::theme::*;
use crate::updater::{self, UpdaterController};
use eframe::egui::{self, Align2, Color32, Frame, Rect, Stroke, StrokeKind, Ui, pos2, vec2};
use engine::items::SourceKind;
use engine::rank::{self, Focus, Origin, Report, Row};
use engine::simc_json::Tag;
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const RAIL_W: f32 = 316.0;
pub const TOP_H: f32 = 60.0;
pub const PAD: f32 = 20.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tab {
    Overview,
    Upgrades,
    Farm,
    Talents,
    Runs,
    Sim,
}

impl Tab {
    pub const ALL: [Tab; 6] = [
        Tab::Overview,
        Tab::Upgrades,
        Tab::Farm,
        Tab::Talents,
        Tab::Runs,
        Tab::Sim,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Tab::Overview => "Overview",
            Tab::Upgrades => "Upgrades",
            Tab::Farm => "Farm Targets",
            Tab::Talents => "Talents",
            Tab::Runs => "Runs",
            Tab::Sim => "Sim & Import",
        }
    }
    pub fn parse(s: &str) -> Option<Tab> {
        let norm = s.replace([' ', '&'], "");
        if norm.eq_ignore_ascii_case("sim") || norm.eq_ignore_ascii_case("import") {
            return Some(Tab::Sim);
        }
        if norm.eq_ignore_ascii_case("farm") {
            return Some(Tab::Farm);
        }
        Tab::ALL.into_iter().find(|t| {
            t.label()
                .replace([' ', '&'], "")
                .eq_ignore_ascii_case(&norm)
        })
    }
}

#[derive(Default, Clone)]
pub struct Args {
    pub root: Option<PathBuf>,
    pub shot: Option<PathBuf>,
    pub tab: Option<String>,
    pub character: Option<String>,
    pub run: Option<String>,
    pub focus: Option<String>,
    pub size: Option<(f32, f32)>,
}

struct Shot {
    path: PathBuf,
    requested: bool,
    done: Arc<Mutex<bool>>,
}

struct PendingSelect {
    char_key: String,
    run_id: String,
    player: String,
    import_stage: Option<Tag>,
    warning: Option<sim_runner::SimWarning>,
}

type KslResult = Result<(String, usize), String>;

#[derive(Clone, PartialEq, Eq)]
struct KslCacheKey {
    char_key: String,
    run_id: String,
    focus: Focus,
    snapshot_gen: u64,
    ids: BTreeSet<u32>,
}

#[derive(Clone, PartialEq, Eq)]
struct FarmCacheKey {
    char_key: String,
    run_id: String,
    focus: Focus,
    snapshot_gen: u64,
}

#[derive(Default)]
struct SimcProbeCache {
    path: Option<PathBuf>,
    checked_at: Option<Instant>,
    exists: bool,
    #[cfg(test)]
    probe_count: usize,
}

const SIMC_PROBE_TTL: Duration = Duration::from_secs(1);

pub struct App {
    rx: Option<Receiver<Msg>>,
    reload: Option<ReloadHandle>,
    pub chars: Vec<CharData>,
    pub loaded: bool,
    pub raidbots: bool,
    pub status: String,
    pub root: Option<PathBuf>,
    pub app_data: PathBuf,
    pub settings: AppSettings,
    pub sim_ui: SimUiState,
    pub detected_simc: Option<DetectedSimc>,
    pub pending_simc_candidate: Option<PathBuf>,
    simc_probe: RefCell<SimcProbeCache>,
    simc_job: Option<SimcJobHandle>,
    data_job: Option<EngineJobHandle>,
    sim_job: Option<SimJobHandle>,
    import_job: Option<ImportJobHandle>,
    pub updater: UpdaterController,
    pending_select: Option<PendingSelect>,
    pending_toast: Option<(String, bool)>,
    pub char_idx: usize,
    pub gear_sel: HashMap<String, String>,
    pub talent_sel: HashMap<String, String>,
    pub tab: Tab,
    pub focus: Focus,
    pub slot_filter: Option<String>,
    pub source_filter: Option<&'static str>,
    pub targets: HashMap<(String, String), BTreeSet<u32>>,
    pub manual_targets: HashSet<(String, String)>,
    snapshot_gen: u64,
    ksl_cache: Option<(KslCacheKey, KslResult)>,
    #[cfg(test)]
    ksl_rebuilds: usize,
    farm_cache: Option<(FarmCacheKey, Arc<Vec<rank::FarmSource>>)>,
    #[cfg(test)]
    farm_rebuilds: usize,
    pub expanded: Option<String>,
    toast: Option<(String, f64, bool)>,
    shot: Option<Shot>,
    frames: u64,
    args: Args,
    applied_args: bool,
}

impl Drop for App {
    fn drop(&mut self) {
        if let Some(mut job) = self.sim_job.take() {
            job.cancel();
            job.join_if_committing();
            drop(job);
        }
        if let Some(job) = self.simc_job.take() {
            job.cancel();
            drop(job);
        }
        if let Some(job) = self.data_job.take() {
            job.cancel();
            drop(job);
        }
        if let Some(mut job) = self.import_job.take() {
            job.cancel();
            job.join_if_committing();
            drop(job);
        }
    }
}

impl App {
    pub fn new(cc: &eframe::CreationContext, args: Args) -> App {
        install(&cc.egui_ctx);
        let root = model::find_root(args.root.clone());
        let app_data = model::app_data_dir()
            .or_else(|| root.clone())
            .unwrap_or_else(|| PathBuf::from("."));
        let settings = AppSettings::load(&app_data);
        let simc_job = Some(engine_mgr::start_startup_simc_check(
            settings.custom_simc_path.clone(),
            cc.egui_ctx.clone(),
        ));
        let sim_ui = SimUiState {
            checking_simc: true,
            ..Default::default()
        };
        let (rx, reload) = match root.clone() {
            Some(r) => {
                let (rx, rh) = model::start(r, cc.egui_ctx.clone());
                (Some(rx), Some(rh))
            }
            None => (None, None),
        };
        let focus = match args.focus.as_deref() {
            Some("raid") => Focus::Raid,
            Some("both") => Focus::Both,
            _ => Focus::MPlus,
        };
        let mut updater = UpdaterController::default();
        if args.shot.is_none() {
            updater.start_check(false, &cc.egui_ctx);
        }
        App {
            rx,
            reload,
            chars: Vec::new(),
            loaded: false,
            raidbots: false,
            status: String::new(),
            root,
            app_data,
            settings,
            sim_ui,
            detected_simc: None,
            pending_simc_candidate: None,
            simc_probe: RefCell::new(SimcProbeCache::default()),
            simc_job,
            data_job: None,
            sim_job: None,
            import_job: None,
            updater,
            pending_select: None,
            pending_toast: None,
            char_idx: 0,
            gear_sel: HashMap::new(),
            talent_sel: HashMap::new(),
            tab: args
                .tab
                .as_deref()
                .and_then(Tab::parse)
                .unwrap_or(Tab::Overview),
            focus,
            slot_filter: None,
            source_filter: None,
            targets: HashMap::new(),
            manual_targets: HashSet::new(),
            snapshot_gen: 0,
            ksl_cache: None,
            #[cfg(test)]
            ksl_rebuilds: 0,
            farm_cache: None,
            #[cfg(test)]
            farm_rebuilds: 0,
            expanded: None,
            toast: None,
            shot: args.shot.clone().map(|path| Shot {
                path,
                requested: false,
                done: Arc::new(Mutex::new(false)),
            }),
            frames: 0,
            args,
            applied_args: false,
        }
    }

    pub fn save_settings(&mut self) {
        if let Err(e) = self.settings.save(&self.app_data) {
            self.pending_toast = Some((format!("Could not save settings: {e}"), false));
        }
    }

    fn probe_simc_path(&self, path: &Path, force_fresh: bool) -> bool {
        let mut cache = self.simc_probe.borrow_mut();
        if !force_fresh
            && cache.path.as_deref() == Some(path)
            && cache
                .checked_at
                .is_some_and(|t| t.elapsed() < SIMC_PROBE_TTL)
        {
            return cache.exists;
        }
        #[cfg(test)]
        {
            cache.probe_count += 1;
        }
        let exists = path.is_file();
        cache.path = Some(path.to_path_buf());
        cache.checked_at = Some(Instant::now());
        cache.exists = exists;
        exists
    }

    /// Returns the detected `simc` binary path using the ~1s throttled existence cache.
    pub fn simc_binary(&self) -> Option<PathBuf> {
        let path = &self.detected_simc.as_ref()?.path;
        self.probe_simc_path(path, false).then(|| path.clone())
    }

    /// Uncached pre-launch existence check so starting a sim always verifies the binary on disk.
    pub fn simc_binary_fresh(&self) -> Option<PathBuf> {
        let path = &self.detected_simc.as_ref()?.path;
        self.probe_simc_path(path, true).then(|| path.clone())
    }

    pub fn simc_ready(&self) -> bool {
        self.simc_binary().is_some()
    }

    pub fn raidbots_files_ready(&self) -> bool {
        self.raidbots
            || self
                .root
                .as_deref()
                .is_some_and(engine_mgr::raidbots_data_ready)
    }

    pub fn is_downloading(&self) -> bool {
        self.data_job.is_some()
    }

    pub fn is_sim_running(&self) -> bool {
        self.sim_job.is_some()
    }

    pub fn simc_component_state(&self) -> SimcState {
        if self.sim_ui.checking_simc {
            return SimcState::Checking;
        }
        if let Some(d) = &self.detected_simc
            && self.probe_simc_path(&d.path, false)
        {
            return SimcState::Ready {
                version: d.version.clone(),
                path: d.path.clone(),
                is_custom: d.is_custom,
            };
        }
        if let Some(p) = &self.pending_simc_candidate
            && p.is_file()
        {
            return SimcState::Unverified { path: p.clone() };
        }
        SimcState::NotFound
    }

    pub fn raidbots_component_state(&self) -> DataState {
        if self.is_downloading() {
            return DataState::Downloading;
        }
        if !self.raidbots_files_ready() {
            return DataState::NotInstalled;
        }
        let date = self.settings.raidbots_date.clone().or_else(|| {
            let p = self
                .root
                .as_ref()?
                .join("shared")
                .join("raidbots")
                .join("rb_equippable-items.json");
            std::fs::metadata(p).ok()?.modified().ok().map(ymd)
        });
        DataState::Ready(date)
    }

    pub fn begin_raidbots_download(&mut self, ctx: &egui::Context) {
        if self.data_job.is_some() {
            return;
        }
        let Some(root) = self.root.clone() else { return };
        self.sim_ui.setup_error = None;
        self.sim_ui.download_progress = Some(DownloadProgress {
            stage: copy::STATUS_DOWNLOADING.into(),
            done: 0,
            total: None,
        });
        self.data_job = Some(engine_mgr::start_raidbots_data_download(root, ctx.clone()));
    }

    pub fn cancel_download(&mut self) {
        if let Some(job) = self.data_job.take() {
            job.cancel();
        }
        self.sim_ui.download_progress = None;
    }

    pub fn begin_simc_scan(&mut self, ctx: &egui::Context, user_triggered: bool) {
        if self.simc_job.is_some() {
            return;
        }
        if user_triggered {
            self.sim_ui.setup_error = None;
        }
        self.sim_ui.checking_simc = true;
        self.simc_job = Some(engine_mgr::start_simc_scan(
            self.settings.custom_simc_path.clone(),
            user_triggered,
            ctx.clone(),
        ));
    }

    pub fn pick_existing_simc(&mut self, ui: &Ui) {
        if self.simc_job.is_some() {
            return;
        }
        let mut dialog = rfd::FileDialog::new();
        #[cfg(windows)]
        {
            dialog = dialog
                .set_title("Select SimulationCraft executable (simc.exe)")
                .add_filter("SimulationCraft executable", &["exe"]);
        }
        #[cfg(target_os = "macos")]
        {
            dialog = dialog.set_title("Select SimulationCraft (simc or SimulationCraft.app)");
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            dialog = dialog.set_title("Select SimulationCraft binary (simc)");
        }
        let Some(path) = dialog.pick_file() else {
            return;
        };
        self.sim_ui.setup_error = None;
        self.sim_ui.checking_simc = true;
        self.simc_job = Some(engine_mgr::start_verify_simc_binary(path, ui.ctx().clone()));
    }

    pub fn verify_simc_candidate(&mut self, path: PathBuf, ctx: &egui::Context) {
        if self.simc_job.is_some() {
            return;
        }
        self.sim_ui.setup_error = None;
        self.sim_ui.checking_simc = true;
        self.simc_job = Some(engine_mgr::start_verify_simc_binary(path, ctx.clone()));
    }

    pub fn reset_custom_simc(&mut self, ctx: &egui::Context) {
        if let Some(job) = self.simc_job.take() {
            job.cancel();
        }
        self.settings.custom_simc_path = None;
        self.save_settings();
        self.detected_simc = None;
        self.pending_simc_candidate = None;
        self.sim_ui.checking_simc = true;
        self.simc_job = Some(engine_mgr::start_startup_simc_check(None, ctx.clone()));
    }

    pub fn open_simc_download(&mut self, ui: &Ui) {
        if let Err(e) = engine_mgr::open_simc_download_page() {
            self.toast(ui, format!("Could not open browser: {e}"));
        }
    }

    pub fn try_start_local_sim(&mut self, ctx: &egui::Context) {
        if self.sim_job.is_some() {
            return;
        }
        self.sim_ui.refresh_parsed_simc();
        let Some(simc_bin) = self.simc_binary_fresh() else {
            self.sim_ui.local_error = Some(InlineError {
                message: copy::ERR_MISSING_SIMC.into(),
                details: None,
                kind: ErrorKind::MissingSimc,
            });
            return;
        };
        let parsed = match &self.sim_ui.parsed_cache {
            Some(Ok(p)) => p.clone(),
            _ => {
                self.sim_ui.local_error = Some(InlineError {
                    message: copy::ERR_INVALID_SIMC.into(),
                    details: None,
                    kind: ErrorKind::SimProcess,
                });
                return;
            }
        };
        if let sim_runner::SpecSimSupport::UnsupportedHealer {
            spec_display,
            message,
        } = sim_runner::check_spec_sim_support(&parsed)
        {
            self.sim_ui.local_error = Some(InlineError {
                message,
                details: Some(format!(
                    "Unsupported healer spec blocked pre-flight: {spec_display}"
                )),
                kind: ErrorKind::SimProcess,
            });
            return;
        }
        let Some(root) = self.root.clone() else { return };
        let effective_stages =
            sim_runner::normalize_stages_for_class(&parsed.class_token, &self.sim_ui.stages);
        self.sim_ui.local_error = None;
        self.sim_ui.sim_progress = Some(SimProgress {
            stage_idx: 1,
            stage_total: effective_stages.len().max(1),
            stage_label: effective_stages
                .first()
                .map(|t| t.long().to_string())
                .unwrap_or_else(|| "1 Target".into()),
            elapsed_secs: 0,
            log_tail: Vec::new(),
        });
        let req = SimRequest {
            simc_bin,
            root,
            parsed,
            sim_type: self.sim_ui.sim_type,
            drop_ilvl: (self.sim_ui.sim_type == sim_runner::SimType::Droptimizer)
                .then_some(self.sim_ui.drop_ilvl),
            stages: effective_stages,
        };
        self.sim_job = Some(sim_runner::start_local_sim(req, ctx.clone()));
    }

    pub fn cancel_local_sim(&mut self) {
        if let Some(job) = self.sim_job.take() {
            job.cancel();
        }
        self.sim_ui.sim_progress = None;
        self.pending_toast = Some((copy::ERR_CANCELLED.into(), false));
    }

    pub fn cancel_import(&mut self) {
        if let Some(job) = self.import_job.take() {
            job.cancel();
        }
        self.sim_ui.importing_url = false;
        self.sim_ui.importing_local = false;
        self.pending_toast = Some(("Import cancelled.".into(), false));
    }

    pub fn try_start_raidbots_import(&mut self, ctx: &egui::Context) {
        if self.import_job.is_some() {
            return;
        }
        let Some(root) = self.root.clone() else { return };
        let shared_db = self.reload.as_ref().and_then(ReloadHandle::raidbots_db);
        self.sim_ui.import_error = None;
        self.sim_ui.importing_url = true;
        self.import_job = Some(raidbots_import::start_raidbots_url_import(
            self.sim_ui.raidbots_url.clone(),
            root,
            shared_db,
            ctx.clone(),
        ));
    }

    pub fn pick_and_import_local_json(&mut self, ui: &Ui) {
        if self.import_job.is_some() {
            return;
        }
        let Some(root) = self.root.clone() else { return };
        let Some(path) = rfd::FileDialog::new()
            .set_title("Open SimulationCraft or Raidbots JSON report")
            .add_filter("JSON report", &["json"])
            .pick_file()
        else {
            return;
        };
        let shared_db = self.reload.as_ref().and_then(ReloadHandle::raidbots_db);
        self.sim_ui.import_error = None;
        self.sim_ui.importing_local = true;
        self.import_job = Some(raidbots_import::start_local_json_import(
            path,
            root,
            shared_db,
            ui.ctx().clone(),
        ));
    }

    pub fn check_for_updates_manual(&mut self, ctx: &egui::Context) {
        self.updater.start_check(true, ctx);
    }

    pub fn open_github_release(&mut self, ui: &Ui, url: Option<&str>) {
        if let Err(e) = updater::open_github_release_url(url) {
            self.toast(ui, format!("Could not open browser: {e}"));
        }
    }

    fn poll(&mut self) {
        // 1. Poll background model snapshots
        let mut got_snapshot = false;
        if let Some(rx) = &self.rx {
            while let Ok(m) = rx.try_recv() {
                match m {
                    Msg::Snapshot(s) => {
                        let prev_char_key = self.chars.get(self.char_idx).map(|c| c.key.clone());
                        self.chars = s.chars;
                        self.raidbots = s.raidbots;
                        self.loaded = true;
                        self.char_idx = prev_char_key
                            .as_deref()
                            .and_then(|k| self.chars.iter().position(|c| c.key == k))
                            .unwrap_or(0);
                        self.snapshot_gen = self.snapshot_gen.wrapping_add(1);
                        self.targets
                            .retain(|k, _| self.manual_targets.contains(k));
                        self.ksl_cache = None;
                        self.farm_cache = None;
                        got_snapshot = true;
                    }
                    Msg::Status(s) => self.status = s,
                }
            }
        }
        if got_snapshot {
            self.ensure_visible_runs_focused();
            self.try_apply_pending_select();
        }

        // 2a. Poll background simc scanner / verifier
        let mut simc_finished = false;
        let mut simc_disconnected = false;
        let mut simc_save_settings = false;
        if let Some(job) = &self.simc_job {
            loop {
                match job.rx.try_recv() {
                    Ok(msg) => match msg {
                        SimcMsg::StartupDone { outcome } => {
                            self.sim_ui.checking_simc = false;
                            simc_finished = true;
                            match outcome {
                                StartupSimcOutcome::Verified(d) => {
                                    self.settings.simc_version_banner = Some(d.banner.clone());
                                    simc_save_settings = true;
                                    self.detected_simc = Some(d);
                                    self.pending_simc_candidate = None;
                                    self.sim_ui.local_error = None;
                                    if self
                                        .sim_ui
                                        .setup_error
                                        .as_ref()
                                        .is_some_and(|e| e.kind == ErrorKind::MissingSimc)
                                    {
                                        self.sim_ui.setup_error = None;
                                    }
                                }
                                StartupSimcOutcome::UnverifiedCandidate(path) => {
                                    self.detected_simc = None;
                                    self.pending_simc_candidate = Some(path);
                                }
                                StartupSimcOutcome::NotFound => {
                                    self.detected_simc = None;
                                    self.pending_simc_candidate = None;
                                }
                            }
                        }
                        SimcMsg::ScanDone {
                            detected,
                            user_triggered,
                        } => {
                            self.sim_ui.checking_simc = false;
                            simc_finished = true;
                            match detected {
                                Some(d) => {
                                    self.settings.custom_simc_path = Some(d.path.clone());
                                    self.settings.simc_version_banner = Some(d.banner.clone());
                                    simc_save_settings = true;
                                    self.detected_simc = Some(d);
                                    self.pending_simc_candidate = None;
                                    self.sim_ui.local_error = None;
                                    if self
                                        .sim_ui
                                        .setup_error
                                        .as_ref()
                                        .is_some_and(|e| e.kind == ErrorKind::MissingSimc)
                                    {
                                        self.sim_ui.setup_error = None;
                                    }
                                    if user_triggered {
                                        self.pending_toast =
                                            Some(("SimulationCraft detected and verified".into(), false));
                                    }
                                }
                                None => {
                                    self.detected_simc = None;
                                    self.pending_simc_candidate = None;
                                    if user_triggered {
                                        self.pending_toast = Some((
                                            "SimulationCraft not found — install it or browse to simc"
                                                .into(),
                                            false,
                                        ));
                                    }
                                }
                            }
                        }
                        SimcMsg::VerifyDone { result } => {
                            self.sim_ui.checking_simc = false;
                            simc_finished = true;
                            match result {
                                Ok(d) => {
                                    self.settings.custom_simc_path = Some(d.path.clone());
                                    self.settings.simc_version_banner = Some(d.banner.clone());
                                    simc_save_settings = true;
                                    self.detected_simc = Some(d);
                                    self.pending_simc_candidate = None;
                                    self.sim_ui.setup_error = None;
                                    self.sim_ui.local_error = None;
                                    self.pending_toast =
                                        Some(("SimulationCraft binary verified and saved".into(), false));
                                }
                                Err(e) => {
                                    self.sim_ui.setup_error = Some(InlineError {
                                        message: copy::ERR_MISSING_SIMC.into(),
                                        details: Some(e),
                                        kind: ErrorKind::MissingSimc,
                                    });
                                }
                            }
                        }
                        SimcMsg::Cancelled => {
                            self.sim_ui.checking_simc = false;
                            simc_finished = true;
                        }
                    },
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        simc_disconnected = true;
                        break;
                    }
                }
            }
        }
        if simc_save_settings {
            self.save_settings();
        }
        if simc_disconnected && !simc_finished {
            simc_finished = true;
            self.sim_ui.checking_simc = false;
            self.sim_ui.setup_error = Some(InlineError {
                message: "SimulationCraft check stopped unexpectedly. Click Re-scan to try again."
                    .into(),
                details: Some("simc worker channel disconnected before returning a result".into()),
                kind: ErrorKind::MissingSimc,
            });
        }
        if simc_finished {
            self.simc_job = None;
        }

        // 2b. Poll Raidbots static item data HTTPS downloader
        let mut data_finished = false;
        let mut data_disconnected = false;
        let mut data_save_settings = false;
        if let Some(job) = &self.data_job {
            loop {
                match job.rx.try_recv() {
                    Ok(msg) => match msg {
                        EngineMsg::Progress { stage, done, total } => {
                            self.sim_ui.download_progress =
                                Some(DownloadProgress { stage, done, total });
                        }
                        EngineMsg::DownloadDone { raidbots_date } => {
                            data_finished = true;
                            self.sim_ui.download_progress = None;
                            self.sim_ui.setup_error = None;
                            self.settings.raidbots_date = Some(raidbots_date);
                            data_save_settings = true;
                            if let Some(r) = &self.reload {
                                r.trigger(true);
                            }
                            if self.simc_ready() && self.raidbots_files_ready() {
                                self.sim_ui.setup_expanded = Some(false);
                            }
                            self.pending_toast = Some(("Raidbots item data ready".into(), false));
                        }
                        EngineMsg::Failed { message, details } => {
                            data_finished = true;
                            self.sim_ui.download_progress = None;
                            self.sim_ui.setup_error = Some(InlineError {
                                message,
                                details: Some(details),
                                kind: ErrorKind::Download,
                            });
                        }
                        EngineMsg::Cancelled => {
                            data_finished = true;
                            self.sim_ui.download_progress = None;
                        }
                    },
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        data_disconnected = true;
                        break;
                    }
                }
            }
        }
        if data_save_settings {
            self.save_settings();
        }
        if data_disconnected && !data_finished {
            data_finished = true;
            self.sim_ui.download_progress = None;
            self.sim_ui.setup_error = Some(InlineError {
                message: copy::ERR_DOWNLOAD_INTERRUPTED.into(),
                details: Some("Raidbots download worker disconnected unexpectedly".into()),
                kind: ErrorKind::Download,
            });
        }
        if data_finished {
            self.data_job = None;
        }

        // 3. Poll local sim runner
        let mut sim_finished = false;
        let mut sim_disconnected = false;
        if let Some(job) = &self.sim_job {
            loop {
                match job.rx.try_recv() {
                    Ok(msg) => match msg {
                        SimMsg::Progress {
                            stage_idx,
                            stage_total,
                            stage_label,
                            elapsed_secs,
                            log_tail,
                        } => {
                            self.sim_ui.sim_progress = Some(SimProgress {
                                stage_idx,
                                stage_total,
                                stage_label,
                                elapsed_secs,
                                log_tail,
                            });
                        }
                        SimMsg::Completed {
                            char_key,
                            run_id,
                            player,
                            warning,
                        } => {
                            sim_finished = true;
                            self.sim_ui.sim_progress = None;
                            self.sim_ui.local_error = None;
                            self.pending_select = Some(PendingSelect {
                                char_key,
                                run_id,
                                player,
                                import_stage: None,
                                warning,
                            });
                            if let Some(r) = &self.reload {
                                r.trigger(false);
                            }
                        }
                        SimMsg::Cancelled => {
                            sim_finished = true;
                            self.sim_ui.sim_progress = None;
                            self.pending_toast = Some((copy::ERR_CANCELLED.into(), false));
                        }
                        SimMsg::Failed { message, details } => {
                            sim_finished = true;
                            self.sim_ui.sim_progress = None;
                            self.sim_ui.local_error = Some(InlineError {
                                message,
                                details: Some(details),
                                kind: ErrorKind::SimProcess,
                            });
                        }
                    },
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        sim_disconnected = true;
                        break;
                    }
                }
            }
        }
        if sim_disconnected && !sim_finished {
            sim_finished = true;
            self.sim_ui.sim_progress = None;
            self.sim_ui.local_error = Some(InlineError {
                message: copy::ERR_SIM_PROCESS.into(),
                details: Some("local sim worker disconnected unexpectedly".into()),
                kind: ErrorKind::SimProcess,
            });
        }
        if sim_finished {
            self.sim_job = None;
        }

        // 4. Poll Raidbots URL / local JSON importer
        let mut import_finished = false;
        let mut import_disconnected = false;
        if let Some(job) = &self.import_job {
            loop {
                match job.rx.try_recv() {
                    Ok(msg) => match msg {
                        ImportMsg::Done(res) => {
                            import_finished = true;
                            self.sim_ui.importing_url = false;
                            self.sim_ui.importing_local = false;
                            self.sim_ui.import_error = None;
                            self.pending_select = Some(PendingSelect {
                                char_key: res.char_key,
                                run_id: res.run_id,
                                player: res.player,
                                import_stage: Some(res.tag),
                                warning: None,
                            });
                            if let Some(r) = &self.reload {
                                r.trigger(false);
                            }
                        }
                        ImportMsg::Failed {
                            message,
                            details,
                            is_local,
                        } => {
                            import_finished = true;
                            self.sim_ui.importing_url = false;
                            self.sim_ui.importing_local = false;
                            self.sim_ui.import_error = Some(InlineError {
                                message,
                                details: Some(details),
                                kind: if is_local {
                                    ErrorKind::LocalJson
                                } else {
                                    ErrorKind::RaidbotsFetch
                                },
                            });
                        }
                        ImportMsg::Cancelled => {
                            import_finished = true;
                            self.sim_ui.importing_url = false;
                            self.sim_ui.importing_local = false;
                        }
                    },
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        import_disconnected = true;
                        break;
                    }
                }
            }
        }
        if import_disconnected && !import_finished {
            import_finished = true;
            let was_local = self.sim_ui.importing_local;
            self.sim_ui.importing_url = false;
            self.sim_ui.importing_local = false;
            self.sim_ui.import_error = Some(InlineError {
                message: if was_local {
                    copy::ERR_INVALID_LOCAL_JSON.into()
                } else {
                    "Report import stopped unexpectedly. Try again.".into()
                },
                details: Some("import worker channel disconnected unexpectedly".into()),
                kind: if was_local {
                    ErrorKind::LocalJson
                } else {
                    ErrorKind::RaidbotsFetch
                },
            });
        }
        if import_finished {
            self.import_job = None;
        }

        // 5. Poll background update notifier
        self.updater.poll();

        if self.loaded && !self.applied_args {
            self.applied_args = true;
            if let Some(c) = &self.args.character
                && let Some(i) = self.chars.iter().position(|x| x.key.contains(c.as_str()))
            {
                self.char_idx = i;
            }
            if let (Some(r), Some(ch)) = (self.args.run.clone(), self.cur()) {
                let key = ch.key.clone();
                self.gear_sel.insert(key, r);
            }
            self.ensure_visible_runs_focused();
            if self.args.tab.is_none() && self.chars.is_empty() {
                self.tab = Tab::Sim;
            }
        }
    }

    fn try_apply_pending_select(&mut self) {
        let Some(pending) = self.pending_select.as_ref() else {
            return;
        };
        let Some(ci) = self.chars.iter().position(|c| {
            c.key == pending.char_key && c.runs.iter().any(|r| r.run.id == pending.run_id)
        }) else {
            return;
        };
        let pending = self.pending_select.take().unwrap();
        self.char_idx = ci;
        let run_kind = self.chars[ci]
            .find(&pending.run_id)
            .map(|r| r.report.kind);

        match run_kind {
            Some(rank::RunKind::Talents) => {
                self.talent_sel
                    .insert(pending.char_key.clone(), pending.run_id.clone());
                self.tab = Tab::Talents;
            }
            _ => {
                self.gear_sel
                    .insert(pending.char_key.clone(), pending.run_id.clone());
                self.tab = Tab::Overview;
            }
        }
        self.ensure_visible_runs_focused();
        let top_gain_txt = self.chars[ci]
            .find(&pending.run_id)
            .and_then(|r| rank::top_action(&r.report))
            .and_then(|row| row.score)
            .map(|s| format!(" ({})", gain_text(s.pct)))
            .unwrap_or_default();
        self.expanded = None;
        self.slot_filter = None;
        if let Some(warn) = pending.warning {
            let tail: Vec<&str> = warn
                .log_tail
                .iter()
                .map(String::as_str)
                .filter(|l| !l.trim().is_empty())
                .rev()
                .take(2)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let toast_msg = if tail.is_empty() {
                format!("Sim ready — {}{top_gain_txt}\n{}", pending.player, warn.summary)
            } else {
                format!(
                    "Sim ready — {}{top_gain_txt}\n{}\n{}",
                    pending.player,
                    warn.summary,
                    tail.join(" | ")
                )
            };
            self.pending_toast = Some((toast_msg, true));
        } else {
            let toast_msg = if let Some(tag) = pending.import_stage {
                format!(
                    "Report imported — {} ({}){top_gain_txt}",
                    pending.player,
                    tag.long()
                )
            } else {
                format!("Sim ready — {}{top_gain_txt}", pending.player)
            };
            self.pending_toast = Some((toast_msg, false));
        }
    }

    /// Refocuses ONLY the currently visible runs for the active character (selected gear run,
    /// selected talent run, and any newer runs checked by the Overview banner) and ONLY when
    /// their report focus differs from `self.focus`, preserving shared `Arc<RunData>` elsewhere.
    pub fn ensure_visible_runs_focused(&mut self) {
        let focus = self.focus;
        let Some(ch) = self.chars.get_mut(self.char_idx) else {
            return;
        };
        let gear_id = self
            .gear_sel
            .get(&ch.key)
            .filter(|id| ch.find(id).is_some())
            .cloned()
            .or_else(|| ch.default_gear().map(|r| r.run.id.clone()));
        let tal_id = self
            .talent_sel
            .get(&ch.key)
            .filter(|id| ch.find(id).is_some())
            .cloned()
            .or_else(|| ch.latest_talents().map(|r| r.run.id.clone()));
        let gear_modified = gear_id
            .as_deref()
            .and_then(|id| ch.find(id))
            .map(|r| r.run.modified);

        for r in &mut ch.runs {
            let is_visible = Some(r.run.id.as_str()) == gear_id.as_deref()
                || Some(r.run.id.as_str()) == tal_id.as_deref()
                || gear_modified.is_some_and(|gm| r.run.modified > gm);
            if is_visible && r.report.focus != focus {
                rank::refocus(&mut Arc::make_mut(r).report, focus);
            }
        }
    }

    pub fn select_char(&mut self, idx: usize) {
        if idx < self.chars.len() {
            self.char_idx = idx;
            self.expanded = None;
            self.slot_filter = None;
            self.ensure_visible_runs_focused();
        }
    }

    pub fn select_run(&mut self, char_key: String, run_id: String, kind: rank::RunKind) {
        match kind {
            rank::RunKind::Talents => {
                self.talent_sel.insert(char_key, run_id);
                self.tab = Tab::Talents;
            }
            _ => {
                self.gear_sel.insert(char_key, run_id);
                self.expanded = None;
                self.tab = Tab::Overview;
            }
        }
        self.ensure_visible_runs_focused();
    }

    pub fn set_focus(&mut self, f: Focus) {
        self.focus = f;
        self.ensure_visible_runs_focused();
        // Refresh untouched default KeystoneLoot targets for the new focus while preserving
        // any manual checkbox customizations made by the user.
        self.targets.retain(|k, _| self.manual_targets.contains(k));
        self.ksl_cache = None;
        self.farm_cache = None;
    }

    /// Cached `farm_sources` for the active gear run, keyed by `(character, run, focus, snapshot_gen)`.
    pub fn farm_sources_for_gear(&mut self) -> Arc<Vec<rank::FarmSource>> {
        let Some((char_key, run_id)) = self
            .cur()
            .zip(self.gear())
            .map(|(ch, g)| (ch.key.clone(), g.run.id.clone()))
        else {
            return Arc::new(Vec::new());
        };
        let cache_key = FarmCacheKey {
            char_key,
            run_id,
            focus: self.focus,
            snapshot_gen: self.snapshot_gen,
        };
        if let Some((ref cached_key, ref cached_farms)) = self.farm_cache
            && *cached_key == cache_key
        {
            return Arc::clone(cached_farms);
        }
        #[cfg(test)]
        {
            self.farm_rebuilds += 1;
        }
        let farms = self
            .gear()
            .map(|g| rank::farm_sources(&g.report))
            .unwrap_or_default();
        let arc = Arc::new(farms);
        self.farm_cache = Some((cache_key, Arc::clone(&arc)));
        arc
    }

    pub fn cur(&self) -> Option<&CharData> {
        self.chars.get(self.char_idx)
    }

    pub fn gear(&self) -> Option<&Arc<RunData>> {
        let ch = self.cur()?;
        self.gear_sel
            .get(&ch.key)
            .and_then(|id| ch.find(id))
            .or_else(|| ch.default_gear())
    }

    pub fn talents(&self) -> Option<&Arc<RunData>> {
        let ch = self.cur()?;
        self.talent_sel
            .get(&ch.key)
            .and_then(|id| ch.find(id))
            .or_else(|| ch.latest_talents())
    }

    /// Item ids chosen as KeystoneLoot targets for the active gear run.
    pub fn target_ids(&mut self) -> BTreeSet<u32> {
        let Some((key, rep)) = self.gear().map(|g| {
            (
                (self.chars[self.char_idx].key.clone(), g.run.id.clone()),
                &g.report,
            )
        }) else {
            return BTreeSet::new();
        };
        if let Some(t) = self.targets.get(&key) {
            return t.clone();
        }
        let ids: BTreeSet<u32> = rank::default_targets(rep)
            .into_iter()
            .filter_map(|i| rep.rows[i].item_id)
            .collect();
        self.targets.insert(key, ids.clone());
        ids
    }

    pub fn toggle_target(&mut self, id: u32) {
        let _ = self.target_ids();
        let Some(g) = self.gear() else { return };
        let key = (self.chars[self.char_idx].key.clone(), g.run.id.clone());
        self.manual_targets.insert(key.clone());
        let set = self.targets.entry(key).or_default();
        if !set.remove(&id) {
            set.insert(id);
        }
    }

    pub fn ksl(&mut self) -> Result<(String, usize), String> {
        let ids = self.target_ids();
        let (char_key, run_id) = {
            let ch = self.cur().ok_or("no gear run")?;
            let g = self.gear().ok_or("no gear run")?;
            (ch.key.clone(), g.run.id.clone())
        };
        let cache_key = KslCacheKey {
            char_key,
            run_id,
            focus: self.focus,
            snapshot_gen: self.snapshot_gen,
            ids: ids.clone(),
        };
        if let Some((ref cached_key, ref cached_res)) = self.ksl_cache
            && *cached_key == cache_key
        {
            return cached_res.clone();
        }
        #[cfg(test)]
        {
            self.ksl_rebuilds += 1;
        }
        let rep = &self.gear().ok_or("no gear run")?.report;
        let idx = target_rows(rep, &ids);
        let n = idx.len();
        let res = rank::ksl_string(rep, &idx).map(|s| (s, n));
        self.ksl_cache = Some((cache_key, res.clone()));
        res
    }

    pub fn toast(&mut self, ui: &Ui, text: String) {
        self.toast = Some((text, ui.input(|i| i.time), false));
    }

    pub fn toast_warning(&mut self, ui: &Ui, text: String) {
        self.toast = Some((text, ui.input(|i| i.time), true));
    }
}

/// Row indexes of the chosen items, one per item id.
pub fn target_rows(rep: &Report, ids: &BTreeSet<u32>) -> Vec<usize> {
    let mut seen = BTreeSet::new();
    rep.rows
        .iter()
        .enumerate()
        .filter(|(_, r)| r.items.len() == 1 && r.item_id.is_some_and(|id| ids.contains(&id)))
        .filter(|(_, r)| seen.insert(r.item_id))
        .map(|(i, _)| i)
        .collect()
}

/// Stage columns to show: 1T, 2T, 3T, 5T, 8T, and the M+ stage (all simmed combat profiles visible).
pub fn cols(rep: &Report) -> Vec<Tag> {
    let has = |t| rep.baselines.contains_key(&t);
    let mut v = Vec::new();
    if has(Tag::T1) {
        v.push(Tag::T1);
    }
    if has(Tag::T2) {
        v.push(Tag::T2);
    }
    if has(Tag::T3) {
        v.push(Tag::T3);
    }
    if has(Tag::T5) {
        v.push(Tag::T5);
    }
    if has(Tag::T8) {
        v.push(Tag::T8);
    }
    if has(Tag::Route) {
        v.push(Tag::Route);
    } else if has(Tag::Slice) {
        v.push(Tag::Slice);
    }
    v
}

/// The stage the current focus ranks by, shared directly with `engine::rank::ranking_tag`
/// so captions, hero highlights, and whiskers can never diverge from `rank::score`.
pub fn focus_tag(rep: &Report, focus: Focus) -> Option<Tag> {
    rank::ranking_tag(rep, focus)
}

/// The delta plotted by a single focus whisker column.
/// In `Focus::Both`, plots `row.score` (the exact M+ / 1T mean used to rank rows) so a
/// positively ranked row never plots a conflicting negative single-style whisker.
pub fn focus_delta(row: &Row, rep: &Report, focus: Focus) -> Option<engine::rank::Delta> {
    if focus == Focus::Both {
        row.score
    } else {
        focus_tag(rep, focus).and_then(|t| row.deltas.get(&t).copied())
    }
}

/// Tag pill text and color for a row.
pub fn row_tag(r: &Row) -> (&'static str, Color32, bool) {
    if r.score.is_none() {
        return ("NOT SIMMED", MUTED, true);
    }
    if r.noise() {
        return ("WITHIN NOISE", MUTED, true);
    }
    if r.score.is_some_and(|s| s.pct < 0.0) {
        return ("LOSS", LOSS, false);
    }
    match r.origin {
        Origin::Owned => ("IN BAGS", INFO, false),
        Origin::Drop => match r.info.as_ref().map(|i| i.kind) {
            Some(SourceKind::Raid) => ("RAID", GOLD, false),
            Some(SourceKind::Delves) => ("DELVES", INK2, false),
            _ => ("DROP", INK2, false),
        },
        Origin::Catalyst => ("CATALYST", INFO, false),
        Origin::Tier => ("TIER", GOLD, false),
        Origin::Upgrade => ("UPGRADE", WIN, false),
        Origin::Combo => ("COMBO", INK2, false),
        Origin::Talent => ("TALENTS", INK2, false),
        Origin::Other => ("OTHER", MUTED, false),
    }
}

/// Class color from SimC's spec text, e.g. "Subtlety Rogue".
pub fn spec_color(spec: &str) -> Color32 {
    for c in [
        "Death Knight",
        "Demon Hunter",
        "Hunter",
        "Rogue",
        "Shaman",
        "Druid",
        "Warlock",
        "Mage",
        "Priest",
        "Monk",
        "Paladin",
        "Warrior",
        "Evoker",
    ] {
        if spec.ends_with(c) {
            return class_color(c);
        }
    }
    INK
}

/// `2026-12-06` from a file time.
pub fn ymd(t: std::time::SystemTime) -> String {
    let secs = t
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y}-{m:02}-{d:02}")
}

impl eframe::App for App {
    fn clear_color(&self, _v: &egui::Visuals) -> [f32; 4] {
        BG.to_normalized_gamma_f32()
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let native = ctx.content_rect().size() * ctx.zoom_factor();
        let zoom = (native.x / 2560.0).min(native.y / 1440.0).clamp(1.0, 1.5);
        if (zoom - ctx.zoom_factor()).abs() > 0.02 {
            ctx.set_zoom_factor(zoom);
        }
        self.poll();
        if !ctx.text_edit_focused() {
            let mut copy_ksl_shortcut = false;
            ctx.input(|i| {
                if i.modifiers.command && !i.modifiers.alt {
                    if i.modifiers.shift && i.key_pressed(egui::Key::C) {
                        copy_ksl_shortcut = true;
                    } else if !i.modifiers.shift {
                        for (idx, key) in [
                            egui::Key::Num1,
                            egui::Key::Num2,
                            egui::Key::Num3,
                            egui::Key::Num4,
                            egui::Key::Num5,
                            egui::Key::Num6,
                        ]
                        .into_iter()
                        .enumerate()
                        {
                            if i.key_pressed(key) {
                                self.tab = Tab::ALL[idx];
                            }
                        }
                    }
                }
            });
            if copy_ksl_shortcut {
                match self.ksl() {
                    Ok((s, n)) => {
                        ctx.copy_text(s);
                        self.pending_toast =
                            Some((format!("Copied KeystoneLoot string with {n} items"), false));
                    }
                    Err(e) => {
                        self.pending_toast =
                            Some((format!("Cannot copy KeystoneLoot string: {e}"), false));
                    }
                }
            }
        }
        if let Some((t, is_warn)) = self.pending_toast.take() {
            if is_warn {
                self.toast_warning(ui, t);
            } else {
                self.toast(ui, t);
            }
        }
        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG))
            .show(ui, |ui| {
                let full = ui.max_rect();
                let rail = Rect::from_min_max(pos2(full.right() - RAIL_W, full.top()), full.right_bottom());
                let main = Rect::from_min_max(full.min, pos2(rail.left(), full.bottom()));
                at(ui, rail, |ui| self.rail(ui, rail));
                let top = Rect::from_min_size(main.min, vec2(main.width(), TOP_H));
                at(ui, top, |ui| self.top_bar(ui, top));
                let mut body_top = top.bottom();
                if self.updater.drawer_open {
                    let drawer_bounds = Rect::from_min_max(
                        pos2(main.left() + PAD, body_top),
                        pos2(main.right() - PAD, main.bottom() - PAD),
                    );
                    let used_h = at(ui, drawer_bounds, |ui| {
                        sim_view::draw_update_drawer(self, ui)
                    });
                    if used_h > 0.0 {
                        body_top += used_h + 10.0;
                    }
                }
                if self.tab != Tab::Sim
                    && !self.chars.is_empty()
                    && !self.settings.setup_banner_dismissed
                    && ((!self.simc_ready() && !self.sim_ui.checking_simc)
                        || !self.raidbots_files_ready())
                {
                    let banner_bounds = Rect::from_min_max(
                        pos2(main.left() + PAD, body_top),
                        pos2(main.right() - PAD, main.bottom() - PAD),
                    );
                    let banner_h =
                        at(ui, banner_bounds, |ui| sim_view::draw_setup_banner(self, ui));
                    if banner_h > 0.0 {
                        body_top += banner_h + 10.0;
                    }
                }
                let body = Rect::from_min_max(
                    pos2(main.left() + PAD, body_top),
                    pos2(main.right() - PAD, main.bottom() - PAD),
                );
                at(ui, body, |ui| {
                    if self.tab == Tab::Sim {
                        sim_view::draw_sim_page(self, ui, body);
                    } else if !self.loaded {
                        empty(ui, body, "Reading sim results…", "");
                    } else if self.chars.is_empty() {
                        sim_view::draw_sim_page(self, ui, body);
                    } else {
                        match self.tab {
                            Tab::Overview => crate::views::overview(self, ui, body),
                            Tab::Upgrades => crate::views::upgrades(self, ui, body),
                            Tab::Farm => crate::views::farm(self, ui, body),
                            Tab::Talents => crate::views::talents(self, ui, body),
                            Tab::Runs => crate::views::runs(self, ui, body),
                            Tab::Sim => sim_view::draw_sim_page(self, ui, body),
                        }
                    }
                });
                self.draw_toast(ui, main);
            });
        self.frames += 1;
        self.screenshot(&ctx);
    }
}

fn empty(ui: &mut Ui, r: Rect, title: &str, body: &str) {
    let p = ui.painter();
    card(p, r);
    p.text(
        r.center() - vec2(0.0, 14.0),
        Align2::CENTER_CENTER,
        title,
        display(20.0),
        INK,
    );
    if !body.is_empty() {
        let w = (r.width() - 80.0).min(620.0);
        let g = {
            let mut j = egui::text::LayoutJob::single_section(
                body.to_owned(),
                egui::TextFormat {
                    font_id: body_font(),
                    color: INK2,
                    ..Default::default()
                },
            );
            j.wrap.max_width = w;
            j.halign = egui::Align::Center;
            p.layout_job(j)
        };
        p.galley(pos2(r.center().x, r.center().y + 10.0), g, INK2);
    }
}

fn body_font() -> egui::FontId {
    body(14.5)
}

impl App {
    fn top_bar(&mut self, ui: &mut Ui, r: Rect) {
        let p = ui.painter().clone();
        let mut x = r.left() + PAD;
        let y0 = r.top() + 14.0;
        let compact = r.width() < 920.0;
        for (idx, t) in Tab::ALL.into_iter().enumerate() {
            let w = if compact {
                tab_width(&p, t.label()) - 8.0
            } else {
                tab_width(&p, t.label())
            };
            let tr = Rect::from_min_size(pos2(x, y0), vec2(w, 34.0));
            let resp = tab(ui, tr, t.label(), self.tab == t, t.label())
                .on_hover_text(format!("{} (Ctrl+{})", t.label(), idx + 1));
            if resp.clicked() {
                self.tab = t;
            }
            x += w + 2.0;
        }

        // Rightmost: compact Engine Status Dot pill (green dot + "simc", orange "Sync…/Scan…", or amber "Setup").
        let engine_ok = self.simc_ready() && self.raidbots_files_ready();
        let status_label = if self.is_downloading() {
            "Sync…"
        } else if self.sim_ui.checking_simc {
            "Scan…"
        } else if engine_ok {
            "simc"
        } else {
            "Setup"
        };
        let dot_col = if self.is_downloading() || self.sim_ui.checking_simc {
            ORANGE
        } else if engine_ok {
            WIN
        } else {
            GOLD
        };
        let label_g = p.layout_no_wrap(status_label.to_owned(), monob(11.5), dot_col);
        let pill_w = label_g.size().x + 26.0;
        let pill_r = Rect::from_min_size(
            pos2(r.right() - PAD - pill_w, y0 + 4.0),
            vec2(pill_w, 26.0),
        );
        let status_resp = ui
            .interact(pill_r, ui.scope_id().with("engine-dot"), egui::Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(if engine_ok {
                "SimulationCraft & Raidbots item data ready — click to manage"
            } else {
                "SimulationCraft or Raidbots item data needs setup — click to configure"
            });
        p.rect_filled(
            pill_r,
            4.0,
            if status_resp.hovered() { SURFACE2 } else { WELL },
        );
        p.rect_stroke(
            pill_r,
            4.0,
            Stroke::new(1.0, dot_col.gamma_multiply(0.55)),
            StrokeKind::Inside,
        );
        if status_resp.has_focus() {
            focus_ring(&p, pill_r, 4.0);
        }
        p.circle_filled(pos2(pill_r.left() + 10.0, pill_r.center().y), 3.5, dot_col);
        p.galley(
            pos2(pill_r.left() + 18.0, pill_r.center().y - label_g.size().y / 2.0),
            label_g,
            dot_col,
        );
        if status_resp.clicked() {
            self.tab = Tab::Sim;
            if !engine_ok {
                self.sim_ui.setup_expanded = Some(true);
            }
        }

        let items = ["M+", "Raid", "Both"];
        let sw = segmented_width(&p, &items).max(144.0);
        let sr = Rect::from_min_size(pos2(pill_r.left() - 10.0 - sw, y0 + 3.0), vec2(sw, 28.0));
        let on = match self.focus {
            Focus::MPlus => 0,
            Focus::Raid => 1,
            Focus::Both => 2,
        };
        if let Some(i) = segmented(ui, sr, &items, on, "focus") {
            self.set_focus([Focus::MPlus, Focus::Raid, Focus::Both][i]);
        }
        let update_pill = self.updater.top_bar_pill_text();
        let rank_by_w = p.layout_no_wrap("RANK BY".to_owned(), semi(12.0), INK2).size().x;
        let up_pill_w = update_pill.as_ref().map(|t| {
            p.layout_no_wrap(t.clone(), semi(12.5), ORANGE_HI).size().x + 28.0
        });
        let show_rank_by = !compact
            && match up_pill_w {
                Some(uw) => x + 8.0 + uw + 8.0 + rank_by_w + 10.0 <= sr.left(),
                None => true,
            };
        let mut right_anchor = sr.left();
        if show_rank_by {
            let lbl_r = text_at(
                &p,
                pos2(sr.left() - 10.0, sr.center().y),
                Align2::RIGHT_CENTER,
                "RANK BY",
                semi(12.0),
                INK2,
                90.0,
            );
            right_anchor = lbl_r.left();
        }
        if let (Some(up_text), Some(uw)) = (update_pill, up_pill_w) {
            let up_r = Rect::from_min_size(
                pos2(right_anchor - 8.0 - uw, y0 + 4.0),
                vec2(uw, 26.0),
            );
            let up_resp = ui
                .interact(
                    up_r,
                    ui.scope_id().with("app-update-pill"),
                    egui::Sense::click(),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text("View app update details");
            let fill = if up_resp.hovered() || self.updater.drawer_open {
                SURFACE2
            } else {
                ORANGE_BG
            };
            let stroke_col = if up_resp.hovered() || self.updater.drawer_open {
                ORANGE_HI
            } else {
                ORANGE
            };
            p.rect_filled(up_r, 5.0, fill);
            p.rect_stroke(
                up_r,
                5.0,
                Stroke::new(1.0, stroke_col),
                StrokeKind::Inside,
            );
            if up_resp.has_focus() {
                focus_ring(&p, up_r, 5.0);
            }
            p.circle_filled(pos2(up_r.left() + 10.0, up_r.center().y), 3.5, ORANGE);
            let g = p.layout_no_wrap(up_text, semi(12.5), ORANGE_HI);
            p.galley(
                pos2(up_r.left() + 18.0, up_r.center().y - g.size().y / 2.0),
                g,
                ORANGE_HI,
            );
            if up_resp.clicked() {
                self.updater.drawer_open = !self.updater.drawer_open;
            }
        }
    }

    fn rail(&mut self, ui: &mut Ui, r: Rect) {
        let p = ui.painter().clone();
        p.rect_filled(r, 0.0, RAIL);
        p.line_segment([r.left_top(), r.left_bottom()], Stroke::new(1.0, BORDER));
        let bx = r.left() + 20.0;
        let bright = r.right() - 20.0;
        // Brand row (pinned above scroll area).
        mark(&p, pos2(bx + 11.0, r.top() + 29.0), 11.0);
        p.galley(
            pos2(bx + 30.0, r.top() + 20.0),
            p.layout_job(job("SIM COACH", display(15.0), INK, 2.2)),
            INK,
        );
        text_at(
            &p,
            pos2(bright, r.top() + 29.0),
            Align2::RIGHT_CENTER,
            env!("CARGO_PKG_VERSION"),
            mono(11.5),
            MUTED,
            80.0,
        );
        let top_div = r.top() + 58.0;
        p.line_segment(
            [pos2(r.left(), top_div), pos2(r.right(), top_div)],
            Stroke::new(1.0, BORDER),
        );
        if self.cur().is_none() {
            return;
        }

        let scroll_bounds = Rect::from_min_max(pos2(r.left() + 1.0, top_div + 1.0), r.right_bottom());
        let mut clicked_char: Option<usize> = None;
        let mut copied_ksl: Option<(String, usize)> = None;
        at(ui, scroll_bounds, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("rail_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let avail_w = ui.available_width().max(240.0);
                    let pad = 20.0;
                    let w = (avail_w - 2.0 * pad).max(200.0);

                    // Pre-calculate content height so we can paint onto a cleanly allocated canvas
                    // inside the ScrollArea while keeping exact visual layout and interaction rects.
                    let (name, spec) = {
                        let c = self.cur().unwrap();
                        (c.name(), c.spec())
                    };
                    let ilvl = self.gear().map(|g| g.report.ilevel).unwrap_or(0.0);
                    let names: Vec<String> = self.chars.iter().map(|c| c.name()).collect();
                    let p_meas = ui.painter().clone();

                    // Pre-measure wrapping character chip rows.
                    let mut chip_positions: Vec<(usize, f32, f32, f32)> = Vec::new();
                    let mut chips_h = 0.0f32;
                    if names.len() > 1 {
                        let mut cx = 0.0f32;
                        let mut cy = 0.0f32;
                        for (i, n) in names.iter().enumerate() {
                            let cw = (p_meas
                                .layout_no_wrap(n.clone(), semi(12.0), INK2)
                                .size()
                                .x
                                + 16.0)
                                .min(w);
                            if cx > 0.0 && cx + cw > w {
                                cx = 0.0;
                                cy += 28.0;
                            }
                            chip_positions.push((i, cx, cy, cw));
                            cx += cw + 6.0;
                        }
                        chips_h = cy + 32.0;
                    }

                    let baselines_n = self
                        .gear()
                        .map(|g| g.report.baselines.len())
                        .unwrap_or(0);
                    let tal_run = self.talents().cloned();
                    let (verdict, detail) =
                        talent_verdict(tal_run.as_ref().map(|t| &t.report), false);
                    let tal_detail_h = {
                        let mut j = egui::text::LayoutJob::single_section(
                            detail.clone(),
                            egui::TextFormat {
                                font_id: body(13.5),
                                color: INK2,
                                ..Default::default()
                            },
                        );
                        j.wrap.max_width = w;
                        p_meas.layout_job(j).size().y
                    };
                    let tal_meta_h = if tal_run.is_some() { 20.0 } else { 0.0 };

                    let active_stages_n = self
                        .gear()
                        .map(|g| {
                            Tag::ALL
                                .iter()
                                .filter(|t| g.run.stages.contains_key(t))
                                .count()
                        })
                        .unwrap_or(0);
                    let stage_errors: Vec<String> = self
                        .gear()
                        .map(|g| g.report.stage_errors.clone())
                        .unwrap_or_default();
                    let stage_err_h: f32 = stage_errors
                        .iter()
                        .map(|e| {
                            let mut j = egui::text::LayoutJob::single_section(
                                e.clone(),
                                egui::TextFormat {
                                    font_id: body(12.5),
                                    color: LOSS,
                                    ..Default::default()
                                },
                            );
                            j.wrap.max_width = w;
                            p_meas.layout_job(j).size().y + 4.0
                        })
                        .sum();

                    let note = if !self.status.is_empty() {
                        self.status.clone()
                    } else if self.raidbots {
                        "Item names and sources from Raidbots data and candidates.json.".to_string()
                    } else {
                        "Item names from candidates.json.".to_string()
                    };
                    let note_galley = {
                        let mut j = egui::text::LayoutJob::single_section(
                            note,
                            egui::TextFormat {
                                font_id: body(12.0),
                                color: MUTED,
                                ..Default::default()
                            },
                        );
                        j.wrap.max_width = w;
                        p_meas.layout_job(j)
                    };

                    let content_h = 14.0
                        + 34.0
                        + 24.0
                        + chips_h
                        + 4.0
                        + (baselines_n as f32) * 24.0
                        + 10.0
                        + 16.0
                        + 128.0
                        + 18.0
                        + 16.0
                        + 26.0
                        + tal_meta_h
                        + 22.0
                        + tal_detail_h
                        + 16.0
                        + 16.0
                        + 26.0
                        + if self.gear().is_some() {
                            26.0 + (active_stages_n as f32) * 24.0 + stage_err_h
                        } else {
                            0.0
                        }
                        + 24.0
                        + note_galley.size().y
                        + 16.0;
                    let total_h = content_h.max(scroll_bounds.height());
                    let (canvas, _) =
                        ui.allocate_exact_size(vec2(avail_w, total_h), egui::Sense::hover());
                    let p = ui.painter().clone();
                    let x = canvas.left() + pad;
                    let right = canvas.right() - pad;
                    let mut y = canvas.top() + 14.0;

                    // Character.
                    text_at(
                        &p,
                        pos2(x, y),
                        Align2::LEFT_TOP,
                        &name,
                        display(24.0),
                        spec_color(&spec),
                        w,
                    );
                    y += 34.0;
                    let line = if ilvl > 0.0 {
                        format!("{spec} · ilvl {ilvl:.0}")
                    } else {
                        spec.clone()
                    };
                    text_at(&p, pos2(x, y), Align2::LEFT_TOP, &line, body(14.0), INK2, w);
                    y += 24.0;
                    if !chip_positions.is_empty() {
                        for (i, cx, cy, cw) in &chip_positions {
                            let n = &names[*i];
                            let cr = Rect::from_min_size(pos2(x + *cx, y + *cy), vec2(*cw, 22.0));
                            let on = *i == self.char_idx;
                            let resp = ui
                                .interact(
                                    cr,
                                    ui.scope_id().with(("char", *i)),
                                    egui::Sense::click(),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand);
                            p.rect_filled(cr, 3.0, if on { SURFACE2 } else { WELL });
                            p.rect_stroke(
                                cr,
                                3.0,
                                Stroke::new(1.0, if on { BORDER_HI } else { BORDER }),
                                StrokeKind::Inside,
                            );
                            if resp.has_focus() {
                                focus_ring(&p, cr, 3.0);
                            }
                            text_at(
                                &p,
                                cr.center(),
                                Align2::CENTER_CENTER,
                                n,
                                semi(12.0),
                                if on {
                                    INK
                                } else if resp.hovered() {
                                    INK2
                                } else {
                                    MUTED
                                },
                                cr.width() - 8.0,
                            );
                            if resp.clicked() {
                                clicked_char = Some(*i);
                            }
                        }
                        y += chips_h;
                    }

                    // Baselines of the active gear run (tabular right-aligned DPS column).
                    y += 4.0;
                    if let Some(g) = self.gear() {
                        let max_err_w = g
                            .report
                            .baselines
                            .values()
                            .map(|b| {
                                p.layout_no_wrap(
                                    format!("±{}", thousands(b.err)),
                                    mono(11.5),
                                    MUTED,
                                )
                                .size()
                                .x
                            })
                            .fold(40.0f32, f32::max)
                            .min(64.0);
                        let dps_right = right - max_err_w - 8.0;
                        for (t, b) in &g.report.baselines {
                            text_at(
                                &p,
                                pos2(x, y + 9.0),
                                Align2::LEFT_CENTER,
                                t.long(),
                                body(14.0),
                                INK2,
                                (dps_right - x - 76.0).max(80.0),
                            );
                            text_at(
                                &p,
                                pos2(right, y + 9.0),
                                Align2::RIGHT_CENTER,
                                &format!("±{}", thousands(b.err)),
                                mono(11.5),
                                MUTED,
                                max_err_w + 4.0,
                            );
                            text_at(
                                &p,
                                pos2(dps_right, y + 9.0),
                                Align2::RIGHT_CENTER,
                                &thousands(b.mean),
                                monob(15.0),
                                INK,
                                120.0,
                            );
                            y += 24.0;
                        }
                    }
                    y += 10.0;
                    p.line_segment(
                        [pos2(canvas.left(), y), pos2(canvas.right(), y)],
                        Stroke::new(1.0, BORDER),
                    );

                    // KeystoneLoot box (symmetrical 12px horizontal insets inside card).
                    y += 16.0;
                    let ksl = self.ksl();
                    let n_targets = ksl.as_ref().map(|k| k.1).unwrap_or(0);
                    let box_r = Rect::from_min_size(pos2(x - 6.0, y), vec2(w + 12.0, 128.0));
                    p.rect_filled(box_r, 5.0, ORANGE_BG);
                    p.rect_stroke(
                        box_r,
                        5.0,
                        Stroke::new(1.0, ORANGE.gamma_multiply(0.55)),
                        StrokeKind::Inside,
                    );
                    let ksl_pad = 12.0;
                    let ksl_in_left = box_r.left() + ksl_pad;
                    let ksl_in_right = box_r.right() - ksl_pad;
                    let ksl_in_w = box_r.width() - 2.0 * ksl_pad;
                    p.galley(
                        pos2(ksl_in_left, y + 12.0),
                        p.layout_job(job("KEYSTONELOOT", display(12.5), ORANGE, 1.6)),
                        ORANGE,
                    );
                    text_at(
                        &p,
                        pos2(ksl_in_right, y + 20.0),
                        Align2::RIGHT_CENTER,
                        &format!(
                            "{n_targets} target{}",
                            if n_targets == 1 { "" } else { "s" }
                        ),
                        body(13.0),
                        INK2,
                        100.0,
                    );
                    let btn = Rect::from_min_size(pos2(ksl_in_left, y + 38.0), vec2(ksl_in_w, 44.0));
                    let enabled = ksl.is_ok();
                    let resp = ui
                        .interact(btn, ui.scope_id().with("copy-ksl"), egui::Sense::click())
                        .on_hover_cursor(if enabled {
                            egui::CursorIcon::PointingHand
                        } else {
                            egui::CursorIcon::NotAllowed
                        })
                        .on_hover_text("Copy KeystoneLoot import string (Ctrl+Shift+C)");
                    let fill = if !enabled {
                        SURFACE2
                    } else if resp.hovered() {
                        ORANGE_HI
                    } else {
                        ORANGE
                    };
                    p.rect_filled(btn, 4.0, fill);
                    if resp.has_focus() {
                        focus_ring(&p, btn, 4.0);
                    }
                    let lbl_g = p.layout_job(job(
                        if enabled { "COPY STRING" } else { "NO TARGETS" },
                        display(14.5),
                        if enabled { BG } else { MUTED },
                        1.8,
                    ));
                    p.galley(btn.center() - lbl_g.size() / 2.0, lbl_g, BG);
                    let preview = match &ksl {
                        Ok((s, _)) => s.clone(),
                        Err(e) => e.clone(),
                    };
                    text_at(
                        &p,
                        pos2(ksl_in_left, y + 104.0),
                        Align2::LEFT_CENTER,
                        &preview,
                        mono(11.5),
                        INK2,
                        ksl_in_w,
                    );
                    if resp.clicked()
                        && let Ok((s, n)) = ksl
                    {
                        copied_ksl = Some((s, n));
                    }
                    y = box_r.bottom() + 18.0;
                    p.line_segment(
                        [pos2(canvas.left(), y), pos2(canvas.right(), y)],
                        Stroke::new(1.0, BORDER),
                    );

                    // Talents verdict (with run ID & date so separate-run provenance is explicit).
                    y += 16.0;
                    heading(&p, pos2(x, y), "TALENTS", ORANGE);
                    y += 26.0;
                    if let Some(tr) = &tal_run {
                        text_at(
                            &p,
                            pos2(x, y),
                            Align2::LEFT_TOP,
                            &format!("{} · {}", tr.run.id, ymd(tr.run.modified)),
                            mono(11.5),
                            MUTED,
                            w,
                        );
                        y += 20.0;
                    }
                    text_at(
                        &p,
                        pos2(x, y),
                        Align2::LEFT_TOP,
                        &verdict,
                        semi(14.5),
                        INK,
                        w,
                    );
                    y += 22.0;
                    let h = paragraph(&p, pos2(x, y), w, &[(&detail, body(13.5), INK2)]);
                    y += h + 16.0;
                    p.line_segment(
                        [pos2(canvas.left(), y), pos2(canvas.right(), y)],
                        Stroke::new(1.0, BORDER),
                    );

                    // Active run.
                    y += 16.0;
                    heading(&p, pos2(x, y), "ACTIVE RUN", ORANGE);
                    y += 26.0;
                    if let Some(g) = self.gear() {
                        let line = format!(
                            "{} · {} · {} sets",
                            g.run.id,
                            ymd(g.run.modified),
                            g.sets()
                        );
                        text_at(&p, pos2(x, y), Align2::LEFT_TOP, &line, semi(14.0), INK, w);
                        y += 26.0;
                        for t in Tag::ALL {
                            if !g.run.stages.contains_key(&t) {
                                continue;
                            }
                            text_at(
                                &p,
                                pos2(x, y),
                                Align2::LEFT_TOP,
                                t.long(),
                                body(14.0),
                                INK2,
                                w - 50.0,
                            );
                            text_at(
                                &p,
                                pos2(right, y),
                                Align2::RIGHT_TOP,
                                "done",
                                semi(13.5),
                                WIN,
                                50.0,
                            );
                            y += 24.0;
                        }
                        for e in &stage_errors {
                            let h = paragraph(&p, pos2(x, y), w, &[(e, body(12.5), LOSS)]);
                            y += h + 4.0;
                        }
                    }

                    // Footer pinned at bottom of canvas when space allows, else placed cleanly below Active Run.
                    let footer_y = (canvas.bottom() - 16.0 - note_galley.size().y).max(y + 18.0);
                    p.galley(pos2(x, footer_y), note_galley, MUTED);
                });
        });

        if let Some(i) = clicked_char {
            self.select_char(i);
        }
        if let Some((s, n)) = copied_ksl {
            ui.ctx().copy_text(s);
            self.toast(ui, format!("Copied KeystoneLoot string with {n} items"));
        }
    }

    fn draw_toast(&mut self, ui: &mut Ui, main: Rect) {
        let now = ui.input(|i| i.time);
        let Some((t, at_t, is_warning)) = &self.toast else {
            return;
        };
        let duration = if *is_warning { 6.5 } else { 2.2 };
        if now - at_t > duration {
            self.toast = None;
            return;
        }
        let p = ui.painter();
        let max_w = (main.width() - 80.0).clamp(240.0, 680.0);
        let g = if *is_warning {
            let mut j = egui::text::LayoutJob::single_section(
                t.clone(),
                egui::TextFormat {
                    font_id: semi(13.0),
                    color: INK,
                    ..Default::default()
                },
            );
            j.wrap.max_width = max_w;
            p.layout_job(j)
        } else {
            p.layout_no_wrap(t.clone(), semi(14.0), INK)
        };
        let pad_y = if *is_warning { 18.0 } else { 16.0 };
        let r = Rect::from_center_size(
            pos2(main.center().x, main.bottom() - (g.size().y / 2.0 + 26.0)),
            g.size() + vec2(28.0, pad_y),
        );
        p.rect_filled(r, 5.0, SURFACE2);
        p.rect_stroke(
            r,
            5.0,
            Stroke::new(1.0, if *is_warning { GOLD } else { WIN_BORDER }),
            StrokeKind::Inside,
        );
        p.galley(r.center() - g.size() / 2.0, g, INK);
        ui.ctx().request_repaint();
    }

    fn screenshot(&mut self, ctx: &egui::Context) {
        let Some(s) = &mut self.shot else { return };
        let ready = self.loaded && (self.raidbots || self.frames > 900) && self.frames > 20;
        if ready && !s.requested {
            s.requested = true;
            let path = s.path.clone();
            let done = s.done.clone();
            let c2 = ctx.clone();
            ctx.request_screenshot(move |img| {
                save_png(&path, &img);
                *done.lock().unwrap() = true;
                c2.request_repaint();
            });
        }
        if *s.done.lock().unwrap() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        ctx.request_repaint();
    }
}

/// One-line talent verdict and its detail sentence.
pub fn talent_verdict(rep: Option<&Report>, on_talents_page: bool) -> (String, String) {
    let Some(rep) = rep else {
        return (
            "No talent sim yet".into(),
            "Sim your saved loadouts as profilesets to compare them here.".into(),
        );
    };
    if let Some(b) = rank::best_talents(rep) {
        let s = b.score.unwrap();
        let tradeoff = if rep.focus == Focus::Both {
            let mplus_tag = [Tag::Route, Tag::Slice, Tag::T5, Tag::T8, Tag::T3, Tag::T2]
                .into_iter()
                .find(|t| b.deltas.contains_key(t));
            let mut losses = Vec::new();
            if let Some(mt) = mplus_tag
                && let Some(d) = b.deltas.get(&mt)
                && !d.noise()
                && d.pct < 0.0
            {
                losses.push(format!("{} on {}", gain_text(d.pct), mt.long()));
            }
            if let Some(d) = b.deltas.get(&Tag::T1)
                && !d.noise()
                && d.pct < 0.0
            {
                losses.push(format!("{} on 1 Target", gain_text(d.pct)));
            }
            if losses.is_empty() {
                String::new()
            } else {
                format!(" Trade-off: {}.", losses.join(", "))
            }
        } else {
            String::new()
        };
        let detail = if on_talents_page {
            format!(
                "{} for {} focus against your current build.{tradeoff}",
                gain_text(s.pct),
                rep.focus.label()
            )
        } else {
            format!(
                "{} for {} focus against your current build.{tradeoff} Copy it on the Talents page.",
                gain_text(s.pct),
                rep.focus.label()
            )
        };
        return (format!("Switch to {}", b.title), detail);
    }
    let n = rep.rows.iter().filter(|r| r.noise()).count();
    (
        "Keep current build".into(),
        format!(
            "None of the {} builds tested beats it for {}; {n} are within noise.",
            rep.rows.len(),
            rep.focus.label()
        ),
    )
}

fn save_png(path: &std::path::Path, img: &egui::ColorImage) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let Ok(file) = std::fs::File::create(path) else {
        return;
    };
    let mut enc = png::Encoder::new(
        std::io::BufWriter::new(file),
        img.width() as u32,
        img.height() as u32,
    );
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let bytes: Vec<u8> = img
        .pixels()
        .iter()
        .flat_map(|c| [c.r(), c.g(), c.b(), 255])
        .collect();
    if let Ok(mut w) = enc.write_header() {
        let _ = w.write_image_data(&bytes);
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;
    use crate::updater::{ReleaseInfo, SemVer, UpdatePhase};

    fn test_app() -> App {
        App {
            rx: None,
            reload: None,
            chars: Vec::new(),
            loaded: true,
            raidbots: true,
            status: String::new(),
            root: None,
            app_data: PathBuf::from("."),
            settings: AppSettings::default(),
            sim_ui: SimUiState::default(),
            detected_simc: None,
            pending_simc_candidate: None,
            simc_probe: RefCell::new(SimcProbeCache::default()),
            simc_job: None,
            data_job: None,
            sim_job: None,
            import_job: None,
            updater: UpdaterController::default(),
            pending_select: None,
            pending_toast: None,
            char_idx: 0,
            gear_sel: HashMap::new(),
            talent_sel: HashMap::new(),
            tab: Tab::Overview,
            focus: Focus::MPlus,
            slot_filter: None,
            source_filter: None,
            targets: HashMap::new(),
            manual_targets: HashSet::new(),
            snapshot_gen: 0,
            ksl_cache: None,
            ksl_rebuilds: 0,
            farm_cache: None,
            farm_rebuilds: 0,
            expanded: None,
            toast: None,
            shot: None,
            frames: 0,
            args: Args::default(),
            applied_args: false,
        }
    }

    fn measure_drawer_height(phase: UpdatePhase) -> f32 {
        let ctx = egui::Context::default();
        install(&ctx);
        let mut app = test_app();
        app.updater.phase = phase;
        app.updater.drawer_open = true;
        let mut measured = 0.0;
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default()
                .frame(Frame::new().fill(BG))
                .show(ui, |ui| {
                    let bounds = Rect::from_min_size(pos2(20.0, 60.0), vec2(920.0, 720.0));
                    measured = at(ui, bounds, |ui| sim_view::draw_update_drawer(&mut app, ui));
                });
        });
        out.textures_delta.clear();
        measured
    }

    #[test]
    fn update_drawer_remains_compact_and_never_expands_to_full_height() {
        let release = ReleaseInfo {
            version: SemVer::parse_strict("0.5.0").unwrap(),
            tag: "v0.5.0".into(),
            summary: "Faster local sim runner and updated Raidbots parser.".into(),
            release_notes_url: "https://github.com/Nemreaper/Nem-Sim-Coach/releases/tag/v0.5.0"
                .into(),
        };
        let avail_h = measure_drawer_height(UpdatePhase::Available(release));
        assert!(
            (40.0..=110.0).contains(&avail_h),
            "Available drawer height should be compact (40..=110px), got {avail_h:.1}px"
        );

        let err_h = measure_drawer_height(UpdatePhase::Error {
            message: updater::copy::ERR_CHECK_FAILED.into(),
            details: None,
        });
        assert!(
            (32.0..=110.0).contains(&err_h),
            "Error drawer height should be compact (32..=110px), got {err_h:.1}px"
        );
    }

    #[test]
    fn s8_ksl_string_is_cached_until_inputs_change() {
        use engine::items::{ItemDb, ItemInfo, SourceKind};
        use engine::rank::{Context, Inputs};
        use engine::runs::Run;
        use engine::simc_json::parse_stage;
        use std::collections::BTreeMap;
        use std::time::SystemTime;

        let json = r#"{
            "version": "1210-01",
            "sim": {
                "options": { "fight_style": "Patchwerk", "desired_targets": 1 },
                "players": [{
                    "name": "Nemreaper",
                    "specialization": "Subtlety Rogue",
                    "collected_data": { "dps": { "mean": 100000.0, "mean_std_dev": 50.0 } }
                }],
                "profilesets": {
                    "results": [
                        {
                            "name": "drop_ring_a",
                            "mean": 104000.0,
                            "mean_std_dev": 50.0,
                            "overrides": { "gear": { "finger1": { "item_id": 158366, "item_level": 334 } } }
                        },
                        {
                            "name": "drop_ring_b",
                            "mean": 103000.0,
                            "mean_std_dev": 50.0,
                            "overrides": { "gear": { "finger2": { "item_id": 158367, "item_level": 334 } } }
                        }
                    ]
                }
            }
        }"#;
        let mut stages = BTreeMap::new();
        stages.insert(Tag::T1, parse_stage(json).unwrap());
        let run = Run {
            id: "drop_scan".into(),
            dir: PathBuf::new(),
            stages: BTreeMap::new(),
            meta: None,
            modified: SystemTime::UNIX_EPOCH,
        };
        let mut db = ItemDb::default();
        for (id, name) in [(158366, "Ring A"), (158367, "Ring B")] {
            db.insert(
                id,
                ItemInfo {
                    name: name.into(),
                    kind: SourceKind::Dungeon,
                    instance: Some("Temple".into()),
                    boss: Some("Boss".into()),
                },
            );
        }
        let inputs = Inputs::default();
        let report = rank::build_from_stages(
            &run,
            &stages,
            &[],
            &Context {
                db: &db,
                inputs: &inputs,
            },
            Focus::Raid,
        );
        let mut app = test_app();
        app.focus = Focus::Raid;
        app.chars.push(CharData {
            key: "rogue/subtlety_nemreaper".into(),
            dir: PathBuf::new(),
            runs: vec![Arc::new(RunData { run, report })],
        });

        let (s1, n1) = app.ksl().unwrap();
        assert_eq!(n1, 2);
        assert_eq!(app.ksl_rebuilds, 1);

        // Repeated calls with identical inputs reuse the cached string.
        let (s2, n2) = app.ksl().unwrap();
        assert_eq!(s1, s2);
        assert_eq!(n2, 2);
        assert_eq!(app.ksl_rebuilds, 1);

        // Toggling a target invalidates and rebuilds once.
        app.toggle_target(158367);
        let (s3, n3) = app.ksl().unwrap();
        assert_eq!(n3, 1);
        assert_ne!(s1, s3);
        assert_eq!(app.ksl_rebuilds, 2);

        // Next call reuses the updated cache entry.
        let (s4, _) = app.ksl().unwrap();
        assert_eq!(s3, s4);
        assert_eq!(app.ksl_rebuilds, 2);
    }

    #[test]
    fn s11_disconnected_worker_channels_clear_jobs_and_surface_errors() {
        use std::sync::atomic::AtomicBool;
        use std::sync::mpsc::channel;

        let mut app = test_app();

        // 1. Disconnected simc_job clears checking_simc + simc_job and sets setup_error.
        let (tx_simc, rx_simc) = channel::<SimcMsg>();
        drop(tx_simc);
        app.sim_ui.checking_simc = true;
        app.simc_job = Some(SimcJobHandle {
            rx: rx_simc,
            cancel: Arc::new(AtomicBool::new(false)),
        });

        // 2. Disconnected data_job clears download_progress + data_job and sets setup_error.
        let (tx_data, rx_data) = channel::<EngineMsg>();
        drop(tx_data);
        app.sim_ui.download_progress = Some(DownloadProgress {
            stage: "Downloading".into(),
            done: 10,
            total: Some(100),
        });
        app.data_job = Some(EngineJobHandle {
            rx: rx_data,
            cancel: Arc::new(AtomicBool::new(false)),
        });

        // 3. Disconnected sim_job clears sim_progress + sim_job and sets local_error.
        let (tx_sim, rx_sim) = channel::<SimMsg>();
        drop(tx_sim);
        app.sim_ui.sim_progress = Some(SimProgress {
            stage_idx: 1,
            stage_total: 1,
            stage_label: "1 Target".into(),
            elapsed_secs: 5,
            log_tail: Vec::new(),
        });
        app.sim_job = Some(SimJobHandle::from_rx_for_test(rx_sim));

        // 4. Disconnected import_job clears importing_url + import_job and sets import_error.
        let (tx_imp, rx_imp) = channel::<ImportMsg>();
        drop(tx_imp);
        app.sim_ui.importing_url = true;
        let (imp_handle, _) = ImportJobHandle::from_rx_for_test(rx_imp);
        app.import_job = Some(imp_handle);

        app.poll();

        assert!(app.simc_job.is_none());
        assert!(!app.sim_ui.checking_simc);
        assert!(app.data_job.is_none());
        assert!(app.sim_ui.download_progress.is_none());
        assert!(app.sim_ui.setup_error.is_some());

        assert!(app.sim_job.is_none());
        assert!(app.sim_ui.sim_progress.is_none());
        assert!(app.sim_ui.local_error.is_some());

        assert!(app.import_job.is_none());
        assert!(!app.sim_ui.importing_url);
        assert!(app.sim_ui.import_error.is_some());

        // 5. cancel_import signals the cancellation flag and clears UI state.
        let (_tx_imp2, rx_imp2) = channel::<ImportMsg>();
        let (imp_handle2, cancel_flag) = ImportJobHandle::from_rx_for_test(rx_imp2);
        app.import_job = Some(imp_handle2);
        app.sim_ui.importing_url = true;
        app.cancel_import();
        assert!(cancel_flag.load(std::sync::atomic::Ordering::Relaxed));
        assert!(app.import_job.is_none());
        assert!(!app.sim_ui.importing_url);
        assert!(!app.sim_ui.importing_local);
    }

    #[test]
    fn f1_focus_change_refreshes_untouched_ksl_defaults_and_preserves_manual_picks() {
        use engine::items::{ItemDb, ItemInfo, SourceKind};
        use engine::rank::{Context, Inputs};
        use engine::runs::Run;
        use engine::simc_json::parse_stage;
        use std::collections::BTreeMap;
        use std::time::SystemTime;

        // Ring A wins on 1T (Raid), loses on 5T (M+); Ring B wins on 5T (M+), loses on 1T (Raid).
        let t1_json = r#"{
            "version": "1210-01",
            "sim": {
                "options": { "fight_style": "Patchwerk", "desired_targets": 1 },
                "players": [{
                    "name": "Nemreaper",
                    "specialization": "Subtlety Rogue",
                    "collected_data": { "dps": { "mean": 100000.0, "mean_std_dev": 50.0 } }
                }],
                "profilesets": {
                    "results": [
                        { "name": "ring_raid", "mean": 105000.0, "mean_std_dev": 50.0,
                          "overrides": { "gear": { "finger1": { "item_id": 158366, "item_level": 334 } } } },
                        { "name": "ring_mplus", "mean": 96000.0, "mean_std_dev": 50.0,
                          "overrides": { "gear": { "finger1": { "item_id": 158367, "item_level": 334 } } } }
                    ]
                }
            }
        }"#;
        let t5_json = r#"{
            "version": "1210-01",
            "sim": {
                "options": { "fight_style": "Patchwerk", "desired_targets": 5 },
                "players": [{
                    "name": "Nemreaper",
                    "specialization": "Subtlety Rogue",
                    "collected_data": { "dps": { "mean": 100000.0, "mean_std_dev": 50.0 } }
                }],
                "profilesets": {
                    "results": [
                        { "name": "ring_raid", "mean": 96000.0, "mean_std_dev": 50.0,
                          "overrides": { "gear": { "finger1": { "item_id": 158366, "item_level": 334 } } } },
                        { "name": "ring_mplus", "mean": 105000.0, "mean_std_dev": 50.0,
                          "overrides": { "gear": { "finger1": { "item_id": 158367, "item_level": 334 } } } }
                    ]
                }
            }
        }"#;
        let mut stages = BTreeMap::new();
        stages.insert(Tag::T1, parse_stage(t1_json).unwrap());
        stages.insert(Tag::T5, parse_stage(t5_json).unwrap());
        let run = Run {
            id: "focus_scan".into(),
            dir: PathBuf::new(),
            stages: BTreeMap::new(),
            meta: None,
            modified: SystemTime::UNIX_EPOCH,
        };
        let mut db = ItemDb::default();
        for (id, name) in [(158366, "Raid Ring"), (158367, "M+ Ring")] {
            db.insert(
                id,
                ItemInfo {
                    name: name.into(),
                    kind: SourceKind::Dungeon,
                    instance: Some("Dungeon".into()),
                    boss: Some("Boss".into()),
                },
            );
        }
        let inputs = Inputs::default();
        let report = rank::build_from_stages(
            &run,
            &stages,
            &[],
            &Context {
                db: &db,
                inputs: &inputs,
            },
            Focus::MPlus,
        );
        let mut app = test_app();
        app.focus = Focus::MPlus;
        app.chars.push(CharData {
            key: "rogue/sub".into(),
            dir: PathBuf::new(),
            runs: vec![Arc::new(RunData { run, report })],
        });

        // Untouched defaults pick the M+ ring initially.
        assert_eq!(app.target_ids(), BTreeSet::from([158367]));

        // Switching to Raid refreshes untouched defaults to the Raid ring.
        app.set_focus(Focus::Raid);
        assert_eq!(app.target_ids(), BTreeSet::from([158366]));

        // Manual customization is preserved across subsequent focus changes.
        app.toggle_target(158367);
        assert_eq!(app.target_ids(), BTreeSet::from([158366, 158367]));
        app.set_focus(Focus::MPlus);
        assert_eq!(app.target_ids(), BTreeSet::from([158366, 158367]));
    }

    #[test]
    fn tab_parse_accepts_farm_shorthand_and_setup_banner_measures_unclipped_height() {
        assert_eq!(Tab::parse("farm"), Some(Tab::Farm));
        assert_eq!(Tab::parse("farmtargets"), Some(Tab::Farm));
        assert_eq!(Tab::parse("sim"), Some(Tab::Sim));

        let ctx = egui::Context::default();
        install(&ctx);
        let mut app = test_app();
        app.chars.push(CharData {
            key: "rogue/sub".into(),
            dir: PathBuf::new(),
            runs: Vec::new(),
        });
        let mut banner_h = 0.0;
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1180.0, 720.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default()
                .frame(Frame::new().fill(BG))
                .show(ui, |ui| {
                    let bounds = Rect::from_min_size(pos2(20.0, 60.0), vec2(824.0, 640.0));
                    banner_h = at(ui, bounds, |ui| sim_view::draw_setup_banner(&mut app, ui));
                });
        });
        out.textures_delta.clear();
        assert!(
            (40.0..=80.0).contains(&banner_h),
            "setup banner should return its unclipped measured height, got {banner_h:.1}px"
        );
    }

    #[test]
    fn cols_includes_8t_alongside_5t_and_focus_delta_uses_mean_in_both_mode() {
        use engine::items::ItemDb;
        use engine::rank::{Context, Inputs};
        use engine::runs::Run;
        use engine::simc_json::parse_stage;
        use std::collections::BTreeMap;
        use std::time::SystemTime;

        let make_stage = |targets: u32, set_mean: f64| {
            let json = format!(
                r#"{{
                "version": "1210-01",
                "sim": {{
                    "options": {{ "fight_style": "Patchwerk", "desired_targets": {targets} }},
                    "players": [{{
                        "name": "Nemreaper",
                        "specialization": "Subtlety Rogue",
                        "collected_data": {{ "dps": {{ "mean": 100000.0, "mean_std_dev": 50.0 }} }}
                    }}],
                    "profilesets": {{
                        "results": [
                            {{ "name": "build_a", "mean": {set_mean}, "mean_std_dev": 50.0,
                               "overrides": {{ "talents": "ABC" }} }}
                        ]
                    }}
                }}
            }}"#
            );
            parse_stage(&json).unwrap()
        };
        let mut stages = BTreeMap::new();
        stages.insert(Tag::T1, make_stage(1, 105950.0)); // +5.95%
        stages.insert(Tag::T5, make_stage(5, 97590.0)); // -2.41%
        stages.insert(Tag::T8, make_stage(8, 98410.0)); // -1.59%
        let run = Run {
            id: "multi_stage".into(),
            dir: PathBuf::new(),
            stages: BTreeMap::new(),
            meta: None,
            modified: SystemTime::UNIX_EPOCH,
        };
        let db = ItemDb::default();
        let inputs = Inputs::default();
        let rep = rank::build_from_stages(
            &run,
            &stages,
            &[],
            &Context {
                db: &db,
                inputs: &inputs,
            },
            Focus::Both,
        );
        // 8T is never hidden when 5T is also simmed.
        assert_eq!(cols(&rep), vec![Tag::T1, Tag::T5, Tag::T8]);
        // M+ focus ranking stage matches engine::rank::score precedence (5T before 8T when no Route/Slice).
        assert_eq!(focus_tag(&rep, Focus::MPlus), Some(Tag::T5));
        assert_eq!(
            focus_delta(&rep.rows[0], &rep, Focus::MPlus).map(|d| d.pct),
            rep.rows[0].deltas.get(&Tag::T5).map(|d| d.pct)
        );
        // In Focus::Both, focus_delta plots the combined mean (~+1.77%), not the negative 8T/5T delta.
        let fd = focus_delta(&rep.rows[0], &rep, Focus::Both).unwrap();
        assert!(
            fd.pct > 1.5 && fd.pct < 2.5,
            "Focus::Both whisker must plot positive mean score, got {:.2}%",
            fd.pct
        );
    }

    #[test]
    fn p1_2_row_tag_displays_not_simmed_when_score_is_none() {
        let row = Row {
            name: "missing_stage_row".into(),
            title: "Missing Stage".into(),
            subtitle: String::new(),
            slot: None,
            items: Vec::new(),
            info: None,
            origin: Origin::Drop,
            talents: None,
            deltas: std::collections::BTreeMap::new(),
            score: None,
            mapped: true,
            replaces: None,
            item_id: None,
        };
        let (lbl, col, dashed) = row_tag(&row);
        assert_eq!(lbl, "NOT SIMMED");
        assert_eq!(col, MUTED);
        assert!(dashed);
    }

    #[test]
    fn p1_7_selected_character_preserved_across_snapshot_insert_remove_and_defaults_when_gone() {
        use std::sync::mpsc::channel;

        let make_char = |key: &str| CharData {
            key: key.into(),
            dir: PathBuf::new(),
            runs: Vec::new(),
        };
        let (tx, rx) = channel();
        let mut app = test_app();
        app.rx = Some(rx);
        app.chars = vec![make_char("hunter/mm_b"), make_char("rogue/sub_c")];
        app.char_idx = 1; // rogue/sub_c selected

        // Insert a character before the selected one -> index shifts 1 -> 2, selection stays rogue/sub_c.
        tx.send(Msg::Snapshot(model::Snapshot {
            chars: vec![
                make_char("deathknight/frost_a"),
                make_char("hunter/mm_b"),
                make_char("rogue/sub_c"),
            ],
            raidbots: true,
        }))
        .unwrap();
        app.poll();
        assert_eq!(app.char_idx, 2);
        assert_eq!(app.cur().unwrap().key, "rogue/sub_c");

        // Remove middle character -> index shifts 2 -> 1, selection stays rogue/sub_c.
        tx.send(Msg::Snapshot(model::Snapshot {
            chars: vec![make_char("deathknight/frost_a"), make_char("rogue/sub_c")],
            raidbots: true,
        }))
        .unwrap();
        app.poll();
        assert_eq!(app.char_idx, 1);
        assert_eq!(app.cur().unwrap().key, "rogue/sub_c");

        // Remove selected character -> defaults to index 0.
        tx.send(Msg::Snapshot(model::Snapshot {
            chars: vec![make_char("deathknight/frost_a"), make_char("hunter/mm_b")],
            raidbots: true,
        }))
        .unwrap();
        app.poll();
        assert_eq!(app.char_idx, 0);
        assert_eq!(app.cur().unwrap().key, "deathknight/frost_a");
    }

    #[test]
    fn p1_12_completed_sim_warning_surfaces_warning_toast_with_log_tail() {
        use engine::items::ItemDb;
        use engine::rank::{Context, Inputs};
        use engine::runs::Run;
        use engine::simc_json::parse_stage;
        use std::collections::BTreeMap;
        use std::sync::mpsc::channel;
        use std::time::SystemTime;

        let (tx_sim, rx_sim) = channel::<SimMsg>();
        let (tx_snap, rx_snap) = channel::<Msg>();
        let mut app = test_app();
        app.sim_job = Some(SimJobHandle::from_rx_for_test(rx_sim));
        app.rx = Some(rx_snap);

        tx_sim
            .send(SimMsg::Completed {
                char_key: "rogue/subtlety_nem".into(),
                run_id: "local_tg_1".into(),
                player: "Nem".into(),
                warning: Some(sim_runner::SimWarning {
                    summary: "Top Gear Pass 2 (multi-slot combos) failed; saved Pass 1.".into(),
                    log_tail: vec!["Pass 2 1 Target exited with code 42".into()],
                }),
            })
            .unwrap();
        app.poll();

        let json = r#"{"version":"1210-01","sim":{"options":{"fight_style":"Patchwerk","desired_targets":1},"players":[{"name":"Nem","specialization":"Subtlety Rogue","collected_data":{"dps":{"mean":100000.0,"mean_std_dev":50.0}}}],"profilesets":{"results":[]}}}"#;
        let mut stages = BTreeMap::new();
        stages.insert(Tag::T1, parse_stage(json).unwrap());
        let run = Run {
            id: "local_tg_1".into(),
            dir: PathBuf::new(),
            stages: BTreeMap::new(),
            meta: None,
            modified: SystemTime::UNIX_EPOCH,
        };
        let db = ItemDb::default();
        let inputs = Inputs::default();
        let report = rank::build_from_stages(&run, &stages, &[], &Context { db: &db, inputs: &inputs }, Focus::MPlus);
        tx_snap
            .send(Msg::Snapshot(model::Snapshot {
                chars: vec![CharData {
                    key: "rogue/subtlety_nem".into(),
                    dir: PathBuf::new(),
                    runs: vec![Arc::new(RunData { run, report })],
                }],
                raidbots: true,
            }))
            .unwrap();
        app.poll();

        let (toast_txt, is_warn) = app
            .pending_toast
            .as_ref()
            .expect("warning toast expected after Pass 2 fallback");
        assert!(*is_warn);
        assert!(toast_txt.contains("Top Gear Pass 2"));
        assert!(toast_txt.contains("exited with code 42"));
    }

    #[test]
    fn p2_4_and_p2_5_refocus_only_visible_runs_farm_cache_and_simc_ready_throttle() {
        use engine::items::{ItemDb, ItemInfo, SourceKind};
        use engine::rank::{Context, Inputs};
        use engine::runs::Run;
        use engine::simc_json::parse_stage;
        use std::collections::BTreeMap;
        use std::time::SystemTime;

        let make_run = |id: &str| {
            let t1 = r#"{"version":"1210-01","sim":{"options":{"fight_style":"Patchwerk","desired_targets":1},"players":[{"name":"Nem","specialization":"Subtlety Rogue","collected_data":{"dps":{"mean":100000.0,"mean_std_dev":50.0}}}],"profilesets":{"results":[{"name":"drop_ring","mean":105000.0,"mean_std_dev":50.0,"overrides":{"gear":{"finger1":{"item_id":158366,"item_level":334}}}}]}}}"#;
            let t5 = r#"{"version":"1210-01","sim":{"options":{"fight_style":"Patchwerk","desired_targets":5},"players":[{"name":"Nem","specialization":"Subtlety Rogue","collected_data":{"dps":{"mean":100000.0,"mean_std_dev":50.0}}}],"profilesets":{"results":[{"name":"drop_ring","mean":98000.0,"mean_std_dev":50.0,"overrides":{"gear":{"finger1":{"item_id":158366,"item_level":334}}}}]}}}"#;
            let mut stages = BTreeMap::new();
            stages.insert(Tag::T1, parse_stage(t1).unwrap());
            stages.insert(Tag::T5, parse_stage(t5).unwrap());
            let run = Run {
                id: id.into(),
                dir: PathBuf::new(),
                stages: BTreeMap::new(),
                meta: None,
                modified: SystemTime::UNIX_EPOCH,
            };
            let mut db = ItemDb::default();
            db.insert(
                158366,
                ItemInfo {
                    name: "Temple Ring".into(),
                    kind: SourceKind::Dungeon,
                    instance: Some("Temple".into()),
                    boss: Some("Galvazzt".into()),
                },
            );
            let inputs = Inputs::default();
            let report = rank::build_from_stages(
                &run,
                &stages,
                &[],
                &Context { db: &db, inputs: &inputs },
                Focus::MPlus,
            );
            Arc::new(RunData { run, report })
        };

        let mut app = test_app();
        app.focus = Focus::MPlus;
        let c0_run = make_run("r0");
        let c1_run = make_run("r1");
        let c1_orig = Arc::clone(&c1_run);
        app.chars = vec![
            CharData {
                key: "rogue/char0".into(),
                dir: PathBuf::new(),
                runs: vec![c0_run],
            },
            CharData {
                key: "rogue/char1".into(),
                dir: PathBuf::new(),
                runs: vec![c1_run],
            },
        ];

        // 1. P2-4: Switching focus to Raid refocuses visible char0 while leaving inactive char1 Arc untouched.
        app.set_focus(Focus::Raid);
        assert_eq!(app.chars[0].runs[0].report.focus, Focus::Raid);
        assert!(
            Arc::ptr_eq(&app.chars[1].runs[0], &c1_orig),
            "inactive character's Arc<RunData> must not be cloned or refocused until selected"
        );
        assert_eq!(app.chars[1].runs[0].report.focus, Focus::MPlus);

        // Selecting char1 refocuses its visible run on demand.
        app.select_char(1);
        assert_eq!(app.chars[1].runs[0].report.focus, Focus::Raid);

        // 2. P2-5a: farm_sources_for_gear caches by (character, run, focus, snapshot_gen).
        let f1 = app.farm_sources_for_gear();
        let f2 = app.farm_sources_for_gear();
        assert!(Arc::ptr_eq(&f1, &f2));
        assert_eq!(app.farm_rebuilds, 1);
        app.set_focus(Focus::MPlus);
        let f3 = app.farm_sources_for_gear();
        assert!(!Arc::ptr_eq(&f1, &f3));
        assert_eq!(app.farm_rebuilds, 2);

        // 3. P2-5c: simc_ready throttles disk checks (~1s) while simc_binary_fresh probes pre-launch.
        let tmp_bin = std::env::temp_dir().join(format!(
            "nem_sim_coach_p2_5_simc_probe_{}.bin",
            std::process::id()
        ));
        std::fs::write(&tmp_bin, b"simc").unwrap();
        app.detected_simc = Some(DetectedSimc {
            path: tmp_bin.clone(),
            version: Some("1210".into()),
            banner: "SimulationCraft 1210".into(),
            is_custom: true,
        });
        for _ in 0..5 {
            assert!(app.simc_ready());
        }
        assert_eq!(
            app.simc_probe.borrow().probe_count,
            1,
            "repeated simc_ready calls within 1s must only stat disk once"
        );
        assert!(app.simc_binary_fresh().is_some());
        assert_eq!(
            app.simc_probe.borrow().probe_count,
            2,
            "pre-launch simc_binary_fresh must force an uncached disk check"
        );
        let _ = std::fs::remove_file(&tmp_bin);
    }
}
