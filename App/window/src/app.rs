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
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};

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
}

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
    simc_job: Option<SimcJobHandle>,
    data_job: Option<EngineJobHandle>,
    sim_job: Option<SimJobHandle>,
    import_job: Option<ImportJobHandle>,
    pub updater: UpdaterController,
    pending_select: Option<PendingSelect>,
    pending_toast: Option<String>,
    pub char_idx: usize,
    pub gear_sel: HashMap<String, String>,
    pub talent_sel: HashMap<String, String>,
    pub tab: Tab,
    pub focus: Focus,
    pub slot_filter: Option<String>,
    pub source_filter: Option<&'static str>,
    pub targets: HashMap<(String, String), BTreeSet<u32>>,
    pub expanded: Option<String>,
    toast: Option<(String, f64)>,
    shot: Option<Shot>,
    frames: u64,
    args: Args,
    applied_args: bool,
}

impl Drop for App {
    fn drop(&mut self) {
        if let Some(job) = self.sim_job.take() {
            job.cancel();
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
        if let Some(job) = self.import_job.take() {
            job.cancel();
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
        let mut sim_ui = SimUiState::default();
        sim_ui.checking_simc = true;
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

    pub fn save_settings(&self) {
        let _ = self.settings.save(&self.app_data);
    }

    pub fn simc_binary(&self) -> Option<PathBuf> {
        self.detected_simc
            .as_ref()
            .map(|d| d.path.clone())
            .filter(|p| p.is_file())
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
            && d.path.is_file()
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
        let Some(simc_bin) = self.simc_binary() else {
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
        let Some(root) = self.root.clone() else { return };
        self.sim_ui.local_error = None;
        self.sim_ui.sim_progress = Some(SimProgress {
            stage_idx: 1,
            stage_total: self.sim_ui.stages.len().max(1),
            stage_label: self
                .sim_ui
                .stages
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
            stages: self.sim_ui.stages.clone(),
        };
        self.sim_job = Some(sim_runner::start_local_sim(req, ctx.clone()));
    }

    pub fn cancel_local_sim(&mut self) {
        if let Some(job) = self.sim_job.take() {
            job.cancel();
        }
        self.sim_ui.sim_progress = None;
        self.pending_toast = Some(copy::ERR_CANCELLED.into());
    }

    pub fn try_start_raidbots_import(&mut self, ctx: &egui::Context) {
        if self.import_job.is_some() {
            return;
        }
        let Some(root) = self.root.clone() else { return };
        self.sim_ui.import_error = None;
        self.sim_ui.importing_url = true;
        self.import_job = Some(raidbots_import::start_raidbots_url_import(
            self.sim_ui.raidbots_url.clone(),
            root,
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
        self.sim_ui.import_error = None;
        self.sim_ui.importing_local = true;
        self.import_job = Some(raidbots_import::start_local_json_import(
            path,
            root,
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
                        self.chars = s.chars;
                        self.raidbots = s.raidbots;
                        self.loaded = true;
                        let f = self.focus;
                        for c in &mut self.chars {
                            for r in &mut c.runs {
                                rank::refocus(&mut r.report, f);
                            }
                        }
                        self.char_idx = self.char_idx.min(self.chars.len().saturating_sub(1));
                        got_snapshot = true;
                    }
                    Msg::Status(s) => self.status = s,
                }
            }
        }
        if got_snapshot {
            self.try_apply_pending_select();
        }

        // 2a. Poll background simc scanner / verifier
        let mut simc_finished = false;
        if let Some(job) = &self.simc_job {
            while let Ok(msg) = job.rx.try_recv() {
                match msg {
                    SimcMsg::StartupDone { outcome } => {
                        self.sim_ui.checking_simc = false;
                        simc_finished = true;
                        match outcome {
                            StartupSimcOutcome::Verified(d) => {
                                self.settings.simc_version_banner = Some(d.banner.clone());
                                self.save_settings();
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
                                self.save_settings();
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
                                        Some("SimulationCraft detected and verified".into());
                                }
                            }
                            None => {
                                self.detected_simc = None;
                                self.pending_simc_candidate = None;
                                if user_triggered {
                                    self.pending_toast = Some(
                                        "SimulationCraft not found — install it or browse to simc"
                                            .into(),
                                    );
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
                                self.save_settings();
                                self.detected_simc = Some(d);
                                self.pending_simc_candidate = None;
                                self.sim_ui.setup_error = None;
                                self.sim_ui.local_error = None;
                                self.pending_toast =
                                    Some("SimulationCraft binary verified and saved".into());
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
                }
            }
        }
        if simc_finished {
            self.simc_job = None;
        }

        // 2b. Poll Raidbots static item data HTTPS downloader
        let mut data_finished = false;
        if let Some(job) = &self.data_job {
            while let Ok(msg) = job.rx.try_recv() {
                match msg {
                    EngineMsg::Progress { stage, done, total } => {
                        self.sim_ui.download_progress = Some(DownloadProgress { stage, done, total });
                    }
                    EngineMsg::DownloadDone { raidbots_date } => {
                        data_finished = true;
                        self.sim_ui.download_progress = None;
                        self.sim_ui.setup_error = None;
                        self.settings.raidbots_date = Some(raidbots_date);
                        self.save_settings();
                        if let Some(r) = &self.reload {
                            r.trigger(true);
                        }
                        if self.simc_ready() && self.raidbots_files_ready() {
                            self.sim_ui.setup_expanded = Some(false);
                        }
                        self.pending_toast = Some("Raidbots item data ready".into());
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
                }
            }
        }
        if data_finished {
            self.data_job = None;
        }

        // 3. Poll local sim runner
        let mut sim_finished = false;
        if let Some(job) = &self.sim_job {
            while let Ok(msg) = job.rx.try_recv() {
                match msg {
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
                    } => {
                        sim_finished = true;
                        self.sim_ui.sim_progress = None;
                        self.sim_ui.local_error = None;
                        self.pending_select = Some(PendingSelect {
                            char_key,
                            run_id,
                            player,
                            import_stage: None,
                        });
                        if let Some(r) = &self.reload {
                            r.trigger(false);
                        }
                    }
                    SimMsg::Cancelled => {
                        sim_finished = true;
                        self.sim_ui.sim_progress = None;
                        self.pending_toast = Some(copy::ERR_CANCELLED.into());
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
                }
            }
        }
        if sim_finished {
            self.sim_job = None;
        }

        // 4. Poll Raidbots URL importer
        let mut import_finished = false;
        if let Some(job) = &self.import_job {
            while let Ok(msg) = job.rx.try_recv() {
                match msg {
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
                }
            }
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
        let top_gain_txt = self.chars[ci]
            .find(&pending.run_id)
            .and_then(|r| rank::top_action(&r.report))
            .and_then(|row| row.score)
            .map(|s| format!(" ({})", gain_text(s.pct)))
            .unwrap_or_default();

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
        self.expanded = None;
        self.slot_filter = None;
        let toast_msg = if let Some(tag) = pending.import_stage {
            format!(
                "Report imported — {} ({}){top_gain_txt}",
                pending.player,
                tag.long()
            )
        } else {
            format!("Sim ready — {}{top_gain_txt}", pending.player)
        };
        self.pending_toast = Some(toast_msg);
    }

    pub fn set_focus(&mut self, f: Focus) {
        self.focus = f;
        for c in &mut self.chars {
            for r in &mut c.runs {
                rank::refocus(&mut r.report, f);
            }
        }
    }

    pub fn cur(&self) -> Option<&CharData> {
        self.chars.get(self.char_idx)
    }

    pub fn gear(&self) -> Option<&RunData> {
        let ch = self.cur()?;
        self.gear_sel
            .get(&ch.key)
            .and_then(|id| ch.find(id))
            .or_else(|| ch.default_gear())
    }

    pub fn talents(&self) -> Option<&RunData> {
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
        let set = self.targets.entry(key).or_default();
        if !set.remove(&id) {
            set.insert(id);
        }
    }

    pub fn ksl(&mut self) -> Result<(String, usize), String> {
        let ids = self.target_ids();
        let rep = &self.gear().ok_or("no gear run")?.report;
        let idx = target_rows(rep, &ids);
        let n = idx.len();
        rank::ksl_string(rep, &idx).map(|s| (s, n))
    }

    pub fn toast(&mut self, ui: &Ui, text: String) {
        self.toast = Some((text, ui.input(|i| i.time)));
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

/// Stage columns to show: 1T, then 5T (or 8T), then the M+ stage.
pub fn cols(rep: &Report) -> Vec<Tag> {
    let has = |t| rep.baselines.contains_key(&t);
    let mut v = Vec::new();
    if has(Tag::T1) {
        v.push(Tag::T1);
    }
    if has(Tag::T5) {
        v.push(Tag::T5);
    } else if has(Tag::T8) {
        v.push(Tag::T8);
    }
    if has(Tag::Route) {
        v.push(Tag::Route);
    } else if has(Tag::Slice) {
        v.push(Tag::Slice);
    }
    v
}

/// The stage the current focus ranks by, for the whisker column.
pub fn focus_tag(rep: &Report, focus: Focus) -> Option<Tag> {
    let c = cols(rep);
    match focus {
        Focus::Raid => c.iter().copied().find(|t| *t == Tag::T1),
        _ => c
            .iter()
            .copied()
            .rev()
            .find(|t| t.is_mplus() || *t == Tag::T5 || *t == Tag::T8),
    }
    .or_else(|| c.last().copied())
}

/// Tag pill text and color for a row.
pub fn row_tag(r: &Row) -> (&'static str, Color32, bool) {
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
        if let Some(t) = self.pending_toast.take() {
            self.toast(ui, t);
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
                    let banner_r = Rect::from_min_size(
                        pos2(main.left() + PAD, body_top),
                        vec2(main.width() - 2.0 * PAD, 44.0),
                    );
                    let shown = at(ui, banner_r, |ui| sim_view::draw_setup_banner(self, ui));
                    if shown {
                        body_top += 54.0;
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
        for t in Tab::ALL {
            let w = if compact {
                tab_width(&p, t.label()) - 8.0
            } else {
                tab_width(&p, t.label())
            };
            let tr = Rect::from_min_size(pos2(x, y0), vec2(w, 34.0));
            if tab(ui, tr, t.label(), self.tab == t, t.label()).clicked() {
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
        let x = r.left() + 20.0;
        let w = r.width() - 40.0;
        let right = r.right() - 20.0;
        // Brand row.
        mark(&p, pos2(x + 11.0, r.top() + 29.0), 11.0);
        p.galley(
            pos2(x + 30.0, r.top() + 20.0),
            p.layout_job(job("SIM COACH", display(15.0), INK, 2.2)),
            INK,
        );
        text_at(
            &p,
            pos2(right, r.top() + 29.0),
            Align2::RIGHT_CENTER,
            env!("CARGO_PKG_VERSION"),
            mono(11.5),
            MUTED,
            80.0,
        );
        let mut y = r.top() + 58.0;
        p.line_segment(
            [pos2(r.left(), y), pos2(r.right(), y)],
            Stroke::new(1.0, BORDER),
        );
        if self.cur().is_none() {
            return;
        }
        // Character.
        y += 14.0;
        let (name, spec) = {
            let c = self.cur().unwrap();
            (c.name(), c.spec())
        };
        let ilvl = self.gear().map(|g| g.report.ilevel).unwrap_or(0.0);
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
        if self.chars.len() > 1 {
            let mut cx = x;
            let names: Vec<String> = self.chars.iter().map(|c| c.name()).collect();
            for (i, n) in names.iter().enumerate() {
                let g = p.layout_no_wrap(n.clone(), semi(12.0), INK2);
                let cr = Rect::from_min_size(pos2(cx, y), vec2(g.size().x + 16.0, 22.0));
                let on = i == self.char_idx;
                let resp = ui
                    .interact(cr, ui.scope_id().with(("char", i)), egui::Sense::click())
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                p.rect_filled(cr, 3.0, if on { SURFACE2 } else { WELL });
                p.rect_stroke(
                    cr,
                    3.0,
                    Stroke::new(1.0, if on { BORDER_HI } else { BORDER }),
                    StrokeKind::Inside,
                );
                p.text(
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
                );
                if resp.clicked() {
                    self.char_idx = i;
                    self.expanded = None;
                    self.slot_filter = None;
                }
                cx = cr.right() + 6.0;
            }
            y += 32.0;
        }
        // Baselines of the active gear run.
        y += 4.0;
        if let Some(g) = self.gear() {
            for (t, b) in &g.report.baselines {
                text_at(
                    &p,
                    pos2(x, y + 9.0),
                    Align2::LEFT_CENTER,
                    t.long(),
                    body(14.0),
                    INK2,
                    120.0,
                );
                let e = text_at(
                    &p,
                    pos2(right, y + 9.0),
                    Align2::RIGHT_CENTER,
                    &format!("±{}", thousands(b.err)),
                    mono(11.5),
                    MUTED,
                    60.0,
                );
                text_at(
                    &p,
                    pos2(e.left() - 8.0, y + 9.0),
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
            [pos2(r.left(), y), pos2(r.right(), y)],
            Stroke::new(1.0, BORDER),
        );
        // KeystoneLoot box.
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
        p.galley(
            pos2(x + 8.0, y + 12.0),
            p.layout_job(job("KEYSTONELOOT", display(12.5), ORANGE, 1.6)),
            ORANGE,
        );
        text_at(
            &p,
            pos2(box_r.right() - 14.0, y + 20.0),
            Align2::RIGHT_CENTER,
            &format!(
                "{n_targets} target{}",
                if n_targets == 1 { "" } else { "s" }
            ),
            body(13.0),
            INK2,
            100.0,
        );
        let btn = Rect::from_min_size(pos2(x + 8.0, y + 38.0), vec2(w - 4.0, 44.0));
        let enabled = ksl.is_ok();
        let resp = ui
            .interact(btn, ui.scope_id().with("copy-ksl"), egui::Sense::click())
            .on_hover_cursor(if enabled {
                egui::CursorIcon::PointingHand
            } else {
                egui::CursorIcon::NotAllowed
            });
        let fill = if !enabled {
            SURFACE2
        } else if resp.hovered() {
            ORANGE_HI
        } else {
            ORANGE
        };
        p.rect_filled(btn, 4.0, fill);
        p.galley(
            btn.center() - vec2(0.0, 0.0) - {
                let g = p.layout_job(job(
                    if enabled { "COPY STRING" } else { "NO TARGETS" },
                    display(14.5),
                    BG,
                    1.8,
                ));
                g.size() / 2.0
            },
            p.layout_job(job(
                if enabled { "COPY STRING" } else { "NO TARGETS" },
                display(14.5),
                if enabled { BG } else { MUTED },
                1.8,
            )),
            BG,
        );
        let preview = match &ksl {
            Ok((s, _)) => s.clone(),
            Err(e) => e.clone(),
        };
        text_at(
            &p,
            pos2(x + 8.0, y + 104.0),
            Align2::LEFT_CENTER,
            &preview,
            mono(11.5),
            INK2,
            w - 4.0,
        );
        if resp.clicked()
            && let Ok((s, n)) = ksl
        {
            ui.ctx().copy_text(s);
            self.toast(ui, format!("Copied KeystoneLoot string with {n} items"));
        }
        y = box_r.bottom() + 18.0;
        p.line_segment(
            [pos2(r.left(), y), pos2(r.right(), y)],
            Stroke::new(1.0, BORDER),
        );
        // Talents verdict.
        y += 16.0;
        heading(&p, pos2(x, y), "TALENTS", ORANGE);
        y += 26.0;
        let (verdict, detail) = talent_verdict(self.talents().map(|t| &t.report));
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
            [pos2(r.left(), y), pos2(r.right(), y)],
            Stroke::new(1.0, BORDER),
        );
        // Active run.
        y += 16.0;
        heading(&p, pos2(x, y), "ACTIVE RUN", ORANGE);
        y += 26.0;
        if let Some(g) = self.gear() {
            let line = format!("{} · {} · {} sets", g.run.id, ymd(g.run.modified), g.sets());
            text_at(&p, pos2(x, y), Align2::LEFT_TOP, &line, semi(14.0), INK, w);
            y += 26.0;
            for t in Tag::ALL {
                let present = g.run.stages.contains_key(&t);
                if !present {
                    continue;
                }
                text_at(
                    &p,
                    pos2(x, y),
                    Align2::LEFT_TOP,
                    t.long(),
                    body(14.0),
                    INK2,
                    w,
                );
                text_at(
                    &p,
                    pos2(right, y),
                    Align2::RIGHT_TOP,
                    "done",
                    semi(13.5),
                    WIN,
                    60.0,
                );
                y += 24.0;
            }
            for e in &g.report.stage_errors {
                let h = paragraph(&p, pos2(x, y), w, &[(e, body(12.5), LOSS)]);
                y += h + 4.0;
            }
        }
        // Footer.
        let note = if !self.status.is_empty() {
            self.status.clone()
        } else if self.raidbots {
            "Item names and sources from Raidbots data and candidates.json.".to_string()
        } else {
            "Item names from candidates.json.".to_string()
        };
        let fy = r.bottom() - 16.0;
        let g = {
            let mut j = egui::text::LayoutJob::single_section(
                note,
                egui::TextFormat {
                    font_id: body(12.0),
                    color: MUTED,
                    ..Default::default()
                },
            );
            j.wrap.max_width = w;
            p.layout_job(j)
        };
        if fy - g.size().y > y + 8.0 {
            p.galley(pos2(x, fy - g.size().y), g, MUTED);
        }
    }

    fn draw_toast(&mut self, ui: &mut Ui, main: Rect) {
        let now = ui.input(|i| i.time);
        let Some((t, at_t)) = &self.toast else { return };
        if now - at_t > 2.2 {
            self.toast = None;
            return;
        }
        let p = ui.painter();
        let g = p.layout_no_wrap(t.clone(), semi(14.0), INK);
        let r = Rect::from_center_size(
            pos2(main.center().x, main.bottom() - 40.0),
            g.size() + vec2(28.0, 16.0),
        );
        p.rect_filled(r, 5.0, SURFACE2);
        p.rect_stroke(r, 5.0, Stroke::new(1.0, WIN_BORDER), StrokeKind::Inside);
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
pub fn talent_verdict(rep: Option<&Report>) -> (String, String) {
    let Some(rep) = rep else {
        return (
            "No talent sim yet".into(),
            "Sim your saved loadouts as profilesets to compare them here.".into(),
        );
    };
    if let Some(b) = rank::best_talents(rep) {
        let s = b.score.unwrap();
        return (
            format!("Switch to {}", b.title),
            format!(
                "{} for {} focus against your current build. Copy it on the Talents page.",
                gain_text(s.pct),
                rep.focus.label()
            ),
        );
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
}
