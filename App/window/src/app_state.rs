//! Headless application workspace state: generic `JobSlot` worker poller, unified throttled
//! `ReadinessProbe` (closing all UI-thread filesystem `stat()` leaks while keeping
//! `simc_binary_fresh()` unthrottled), selection/focus/KSL/farm caches, and coordination commands.
use crate::draw::gain_text;
use crate::engine_mgr::{
    self, AppSettings, DataState, DetectedSimc, EngineJobHandle, EngineMsg, SimcJobHandle, SimcMsg,
    SimcState, StartupSimcOutcome, copy,
};
use crate::model::{self, CharData, Msg, ReloadHandle, RunData};
use crate::raidbots_import::{self, ImportJobHandle, ImportMsg};
use crate::self_update::{
    self, Extractor, FileOps, Launcher, RetryPolicy, SelfUpdateConfig, SelfUpdateError,
    TargetPlatform,
};
use crate::sim_runner::{self, SimJobHandle, SimMsg, SimRequest, WeeklyPlanSimRequest};
use crate::sim_view::{DownloadProgress, ErrorKind, InlineError, SimProgress, SimUiState};
use crate::theme::{GOLD, INFO, INK, INK2, LOSS, MUTED, WIN, readable_class_color};
use crate::updater::{self, UpdateErrorKind, UpdatePhase, UpdaterController};
use eframe::egui::{self, Color32};
use engine::items::SourceKind;
use engine::rank::{self, Focus, Origin, Report, Row};
use engine::simc_json::Tag;
use engine::simc_profile::{BagItem, ParsedSimc, parse_vault_text};
use engine::weekly_plan::{
    MistcrestBalances, UpgradeCatalog, WeeklyPlanSimKind, WeeklyPlanSimResult, WeeklyPlanStore,
};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Tab {
    #[default]
    Overview,
    Upgrades,
    Farm,
    Talents,
    Runs,
    Sim,
    WeeklyPlan,
}

impl Tab {
    pub const ALL: [Tab; 7] = [
        Tab::Overview,
        Tab::Upgrades,
        Tab::Farm,
        Tab::Talents,
        Tab::Runs,
        Tab::Sim,
        Tab::WeeklyPlan,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Tab::Overview => "Overview",
            Tab::Upgrades => "Upgrades",
            Tab::Farm => "Farm Targets",
            Tab::Talents => "Talents",
            Tab::Runs => "Runs",
            Tab::Sim => "Sim & Import",
            Tab::WeeklyPlan => "Weekly Plan",
        }
    }
    pub fn parse(s: &str) -> Option<Tab> {
        let norm = s.replace([' ', '&', '-', '_'], "");
        if norm.eq_ignore_ascii_case("sim") || norm.eq_ignore_ascii_case("import") {
            return Some(Tab::Sim);
        }
        if norm.eq_ignore_ascii_case("farm") {
            return Some(Tab::Farm);
        }
        if norm.eq_ignore_ascii_case("weekly") || norm.eq_ignore_ascii_case("plan") {
            return Some(Tab::WeeklyPlan);
        }
        Tab::ALL.into_iter().find(|t| {
            t.label()
                .replace([' ', '&', '-', '_'], "")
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

/// Trait unifying background worker handles behind [`JobSlot`].
pub trait JobHandle {
    type Msg;
    fn rx(&self) -> &Receiver<Self::Msg>;
    fn cancel_handle(&mut self);
    fn shutdown_handle(&mut self) {
        self.cancel_handle();
    }
}

/// Event emitted by [`JobSlot::poll_with`].
pub enum JobEvent<M> {
    Msg(M),
    Disconnected,
}

/// Generic single-slot background worker poller handling `try_recv`, terminal message clearing,
/// channel disconnection, cancellation, and clean shutdown teardown on drop.
pub struct JobSlot<H: JobHandle> {
    handle: Option<H>,
}

impl<H: JobHandle> Default for JobSlot<H> {
    fn default() -> Self {
        Self { handle: None }
    }
}

impl<H: JobHandle> Drop for JobSlot<H> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl<H: JobHandle> JobSlot<H> {
    pub fn is_active(&self) -> bool {
        self.handle.is_some()
    }

    pub fn set(&mut self, handle: H) {
        self.handle = Some(handle);
    }

    pub fn cancel(&mut self) {
        if let Some(mut h) = self.handle.take() {
            h.cancel_handle();
        }
    }

    /// Signals cancellation to the active worker while retaining the handle until the worker
    /// acknowledges cancellation or disconnects (preventing premature re-entry / staging races).
    #[cfg(test)]
    pub fn signal_cancel(&mut self) {
        if let Some(h) = self.handle.as_mut() {
            h.cancel_handle();
        }
    }

    pub fn shutdown(&mut self) {
        if let Some(mut h) = self.handle.take() {
            h.shutdown_handle();
        }
    }

    /// Drains all queued messages from the worker channel.
    ///
    /// `on_event` returns `true` when a [`JobEvent::Msg`] is terminal (worker finished).
    /// If the channel disconnects before a terminal message arrives, [`JobEvent::Disconnected`]
    /// is delivered once and the slot is cleared.
    pub fn poll_with<F>(&mut self, mut on_event: F)
    where
        F: FnMut(JobEvent<H::Msg>) -> bool,
    {
        let mut msgs = Vec::new();
        let mut disconnected = false;
        if let Some(job) = &self.handle {
            loop {
                match job.rx().try_recv() {
                    Ok(msg) => msgs.push(msg),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        let mut finished = false;
        for msg in msgs {
            if on_event(JobEvent::Msg(msg)) {
                finished = true;
            }
        }
        if disconnected && !finished {
            finished = true;
            let _ = on_event(JobEvent::Disconnected);
        }
        if finished {
            self.handle = None;
        }
    }
}

impl JobHandle for SimcJobHandle {
    type Msg = SimcMsg;
    fn rx(&self) -> &Receiver<SimcMsg> {
        &self.rx
    }
    fn cancel_handle(&mut self) {
        SimcJobHandle::cancel(self);
    }
}

impl JobHandle for EngineJobHandle {
    type Msg = EngineMsg;
    fn rx(&self) -> &Receiver<EngineMsg> {
        &self.rx
    }
    fn cancel_handle(&mut self) {
        EngineJobHandle::cancel(self);
    }
}

impl JobHandle for SimJobHandle {
    type Msg = SimMsg;
    fn rx(&self) -> &Receiver<SimMsg> {
        &self.rx
    }
    fn cancel_handle(&mut self) {
        SimJobHandle::cancel(self);
    }
    fn shutdown_handle(&mut self) {
        SimJobHandle::cancel(self);
        self.join_if_committing();
    }
}

impl JobHandle for ImportJobHandle {
    type Msg = ImportMsg;
    fn rx(&self) -> &Receiver<ImportMsg> {
        &self.rx
    }
    fn cancel_handle(&mut self) {
        ImportJobHandle::cancel(self);
    }
    fn shutdown_handle(&mut self) {
        ImportJobHandle::cancel(self);
        self.join_if_committing();
    }
}

const READINESS_PROBE_TTL: Duration = Duration::from_secs(1);

#[derive(Default)]
struct PathProbeEntry {
    path: Option<PathBuf>,
    checked_at: Option<Instant>,
    exists: bool,
    #[cfg(test)]
    probes: usize,
}

impl PathProbeEntry {
    fn check(&mut self, path: &Path, force_fresh: bool) -> bool {
        if !force_fresh
            && self.path.as_deref() == Some(path)
            && self
                .checked_at
                .is_some_and(|t| t.elapsed() < READINESS_PROBE_TTL)
        {
            return self.exists;
        }
        #[cfg(test)]
        {
            self.probes += 1;
        }
        let exists = path.is_file();
        self.path = Some(path.to_path_buf());
        self.checked_at = Some(Instant::now());
        self.exists = exists;
        exists
    }

    fn invalidate(&mut self) {
        self.checked_at = None;
    }
}

#[derive(Default)]
struct RaidbotsProbeEntry {
    root: Option<PathBuf>,
    checked_at: Option<Instant>,
    ready: bool,
    mtime_date: Option<String>,
    #[cfg(test)]
    probes: usize,
}

impl RaidbotsProbeEntry {
    fn check(&mut self, root: &Path) -> (bool, Option<String>) {
        if self.root.as_deref() == Some(root)
            && self
                .checked_at
                .is_some_and(|t| t.elapsed() < READINESS_PROBE_TTL)
        {
            return (self.ready, self.mtime_date.clone());
        }
        #[cfg(test)]
        {
            self.probes += 1;
        }
        let (ready, mtime_date) = engine_mgr::probe_raidbots_data(root);
        self.root = Some(root.to_path_buf());
        self.checked_at = Some(Instant::now());
        self.ready = ready;
        self.mtime_date = mtime_date.clone();
        (ready, mtime_date)
    }

    fn invalidate(&mut self) {
        self.checked_at = None;
    }
}

/// Unified throttled readiness probe (~1 s TTL) covering all three UI-thread filesystem paths:
/// 1. `detected_simc` binary existence (with explicit uncached `force_fresh` for pre-launch check),
/// 2. `pending_simc_candidate` file existence,
/// 3. Raidbots static data readiness and `rb_equippable-items.json` modification date.
#[derive(Default)]
pub struct ReadinessProbe {
    simc: RefCell<PathProbeEntry>,
    candidate: RefCell<PathProbeEntry>,
    raidbots: RefCell<RaidbotsProbeEntry>,
}

impl ReadinessProbe {
    pub fn probe_simc(&self, path: &Path, force_fresh: bool) -> bool {
        self.simc.borrow_mut().check(path, force_fresh)
    }

    pub fn probe_candidate(&self, path: &Path) -> bool {
        self.candidate.borrow_mut().check(path, false)
    }

    pub fn probe_raidbots(&self, root: &Path) -> (bool, Option<String>) {
        self.raidbots.borrow_mut().check(root)
    }

    pub fn invalidate_simc(&self) {
        self.simc.borrow_mut().invalidate();
        self.candidate.borrow_mut().invalidate();
    }

    pub fn invalidate_raidbots(&self) {
        self.raidbots.borrow_mut().invalidate();
    }

    #[cfg(test)]
    pub(crate) fn probe_counts(&self) -> (usize, usize, usize) {
        (
            self.simc.borrow().probes,
            self.candidate.borrow().probes,
            self.raidbots.borrow().probes,
        )
    }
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

/// Headless desktop workspace state: owns characters, selection, focus, caches, readiness probes,
/// background job slots, and explicit coordination commands.
pub struct WorkspaceState {
    rx: Option<Receiver<Msg>>,
    reload: Option<ReloadHandle>,
    pub chars: Vec<CharData>,
    pub loaded: bool,
    pub raidbots: bool,
    pub has_bonuses: bool,
    pub upgrade_catalog: Option<Arc<UpgradeCatalog>>,
    pub weekly_plan_results: BTreeMap<(String, WeeklyPlanSimKind), WeeklyPlanSimResult>,
    pub weekly_plan_store: WeeklyPlanStore,
    pub weekly_plan_store_warning: Option<String>,
    pub weekly_plan_error: Option<InlineError>,
    pub weekly_plan_running_kind: Option<WeeklyPlanSimKind>,
    /// Ephemeral UI draft buffer for Manual Vault paste keyed by `char_key` (`F4`: never saved
    /// on keystrokes; committed to `weekly_plan_store` only when the user clicks `Parse Vault`).
    pub manual_vault_draft: BTreeMap<String, String>,
    pub status: String,
    pub root: Option<PathBuf>,
    pub app_data: PathBuf,
    pub settings: AppSettings,
    pub sim_ui: SimUiState,
    pub detected_simc: Option<DetectedSimc>,
    pub pending_simc_candidate: Option<PathBuf>,
    readiness: ReadinessProbe,
    sim_job: JobSlot<SimJobHandle>,
    simc_job: JobSlot<SimcJobHandle>,
    data_job: JobSlot<EngineJobHandle>,
    import_job: JobSlot<ImportJobHandle>,
    pub updater: UpdaterController,
    pub install_in_progress: bool,
    pending_select: Option<PendingSelect>,
    pub pending_toast: Option<(String, bool)>,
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
    pub args: Args,
    applied_args: bool,
}

impl Default for WorkspaceState {
    fn default() -> Self {
        Self {
            rx: None,
            reload: None,
            chars: Vec::new(),
            loaded: true,
            raidbots: true,
            has_bonuses: false,
            upgrade_catalog: None,
            weekly_plan_results: BTreeMap::new(),
            weekly_plan_store: WeeklyPlanStore::default(),
            weekly_plan_store_warning: None,
            weekly_plan_error: None,
            weekly_plan_running_kind: None,
            manual_vault_draft: BTreeMap::new(),
            status: String::new(),
            root: None,
            app_data: PathBuf::from("."),
            settings: AppSettings::default(),
            sim_ui: SimUiState::default(),
            detected_simc: None,
            pending_simc_candidate: None,
            readiness: ReadinessProbe::default(),
            simc_job: JobSlot::default(),
            data_job: JobSlot::default(),
            sim_job: JobSlot::default(),
            import_job: JobSlot::default(),
            updater: UpdaterController::default(),
            install_in_progress: false,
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
            #[cfg(test)]
            ksl_rebuilds: 0,
            farm_cache: None,
            #[cfg(test)]
            farm_rebuilds: 0,
            expanded: None,
            args: Args::default(),
            applied_args: false,
        }
    }
}

impl WorkspaceState {
    pub fn start_desktop(ctx: &egui::Context, args: Args) -> Self {
        let root = model::find_root(args.root.clone());
        let app_data = model::app_data_dir()
            .or_else(|| root.clone())
            .unwrap_or_else(|| PathBuf::from("."));
        let settings = AppSettings::load(&app_data);
        let (weekly_plan_store, weekly_plan_store_warning) =
            engine_mgr::load_weekly_plan_store_at(&engine_mgr::weekly_plan_store_path(&app_data));
        let mut simc_job = JobSlot::default();
        simc_job.set(engine_mgr::start_startup_simc_check(
            settings.custom_simc_path.clone(),
            ctx.clone(),
        ));
        let sim_ui = SimUiState {
            checking_simc: true,
            ..Default::default()
        };
        let (rx, reload) = match root.clone() {
            Some(r) => {
                let (rx, rh) = model::start_with_app_data(r, app_data.clone(), ctx.clone());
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
            updater.capability = self_update::check_install_capability(&self_update::RealFileOps);
            #[cfg(not(test))]
            self_update::spawn_startup_cleanup(updater::build_self_update_config(
                app_data.clone(),
                args.root.as_deref(),
            ));
            updater.start_check(false, ctx);
        }
        let tab = args
            .tab
            .as_deref()
            .and_then(Tab::parse)
            .unwrap_or(Tab::Overview);
        Self {
            rx,
            reload,
            loaded: false,
            raidbots: false,
            has_bonuses: false,
            upgrade_catalog: None,
            weekly_plan_results: BTreeMap::new(),
            weekly_plan_store,
            weekly_plan_store_warning,
            weekly_plan_error: None,
            weekly_plan_running_kind: None,
            manual_vault_draft: BTreeMap::new(),
            root,
            app_data,
            settings,
            sim_ui,
            simc_job,
            updater,
            tab,
            focus,
            args,
            ..Default::default()
        }
    }

    pub fn save_weekly_plan_store(&mut self) {
        let path = engine_mgr::weekly_plan_store_path(&self.app_data);
        if let Err(e) = engine_mgr::save_weekly_plan_store_at(&path, &self.weekly_plan_store) {
            self.pending_toast = Some((format!("Could not save Weekly Plan settings: {e}"), false));
        }
    }

    #[cfg(test)]
    pub(crate) fn set_rx_for_test(&mut self, rx: Receiver<Msg>) {
        self.rx = Some(rx);
    }

    /// Canonical character key for Weekly Plan state and isolated result paths (`G1-D1`).
    /// Whenever a `/simc` profile is loaded, ALWAYS keys by `{parsed.class_slug()}/{parsed.char_slug()}`
    /// (matching `sim_runner.rs` and `runs::discover`), falling back to the active discovered
    /// character ONLY when no `/simc` profile is loaded.
    pub fn weekly_plan_char_key(&self) -> Option<String> {
        if let Some(Ok(parsed)) = &self.sim_ui.parsed_cache
            && let (Ok(cls), Ok(ch)) = (parsed.class_slug(), parsed.char_slug())
        {
            return Some(format!("{cls}/{ch}"));
        }
        self.chars.get(self.char_idx).map(|c| c.key.clone())
    }

    /// Returns the effective loot spec token for `parsed` (`loot_spec_override` > `parsed.loot_spec` > `parsed.spec`).
    pub fn effective_loot_spec(&self, parsed: &ParsedSimc) -> String {
        let char_key = self.weekly_plan_char_key();
        if let Some(ref key) = char_key
            && let Some(ovr) = self
                .weekly_plan_store
                .characters
                .get(key)
                .and_then(|c| c.loot_spec_override.as_deref())
            && !ovr.is_empty()
        {
            return ovr.to_string();
        }
        parsed
            .loot_spec
            .clone()
            .unwrap_or_else(|| parsed.spec.clone())
    }

    /// Returns `(balances, is_override)` honoring precedence:
    /// saved `mistcrests_override` > auto-parsed `/simc` `upgrade_currencies` > zeros (`WP-F1`).
    pub fn effective_mistcrests(&self, parsed: &ParsedSimc) -> (MistcrestBalances, bool) {
        if let Some(ref key) = self.weekly_plan_char_key()
            && let Some(ovr) = self
                .weekly_plan_store
                .characters
                .get(key)
                .and_then(|c| c.mistcrests_override)
        {
            return (ovr, true);
        }
        (parsed.upgrade_currencies.unwrap_or_default(), false)
    }

    /// Returns Vault items from `/simc` when present, falling back to parsed `manual_vault_text`.
    pub fn effective_vault_items(&self, parsed: &ParsedSimc) -> Vec<BagItem> {
        if !parsed.vault_items.is_empty() {
            return parsed.vault_items.clone();
        }
        if let Some(ref key) = self.weekly_plan_char_key()
            && let Some(st) = self.weekly_plan_store.characters.get(key)
            && !st.manual_vault_text.trim().is_empty()
        {
            return parse_vault_text(&st.manual_vault_text);
        }
        Vec::new()
    }

    /// Returns a cheap `Arc` clone of the shared `RaidbotsCatalog`, if already loaded off-thread.
    pub fn raidbots_catalog(&self) -> Option<Arc<engine::raidbots_catalog::RaidbotsCatalog>> {
        self.reload
            .as_ref()
            .and_then(ReloadHandle::raidbots_catalog)
    }

    /// Launches an isolated Great Vault or Crest Upgrade simulation inside `sim_job`, honoring
    /// `install_in_progress` and publishing strictly under `<app_data>/WeeklyPlan/<char_key>/` (`WP-F8`).
    pub fn try_start_weekly_plan_sim(&mut self, kind: WeeklyPlanSimKind, ctx: &egui::Context) {
        if self.install_in_progress || self.sim_job.is_active() {
            return;
        }
        self.sim_ui.refresh_parsed_simc();
        let Some(simc_bin) = self.simc_binary_fresh() else {
            self.weekly_plan_error = Some(InlineError {
                message: copy::ERR_MISSING_SIMC.into(),
                details: None,
                kind: ErrorKind::MissingSimc,
            });
            return;
        };
        let parsed = match &self.sim_ui.parsed_cache {
            Some(Ok(p)) => p.clone(),
            _ => {
                self.weekly_plan_error = Some(InlineError {
                    message: copy::ERR_INVALID_SIMC.into(),
                    details: None,
                    kind: ErrorKind::SimProcess,
                });
                return;
            }
        };
        if let engine::simc_profile::SpecSimSupport::UnsupportedHealer {
            spec_display,
            message,
        } = engine::simc_profile::check_spec_sim_support(&parsed)
        {
            self.weekly_plan_error = Some(InlineError {
                message,
                details: Some(format!(
                    "Unsupported healer spec blocked pre-flight: {spec_display}"
                )),
                kind: ErrorKind::SimProcess,
            });
            return;
        }
        let Some(char_key) = self.weekly_plan_char_key() else {
            return;
        };
        let Some(root) = self.root.clone() else {
            return;
        };
        let vault_items = if kind == WeeklyPlanSimKind::Vault {
            self.effective_vault_items(&parsed)
        } else {
            Vec::new()
        };
        let loot_spec = Some(self.effective_loot_spec(&parsed));
        let simc_version = self.detected_simc.as_ref().and_then(|d| d.version.clone());
        let raw_stages = match self.focus {
            Focus::MPlus => vec![Tag::Route],
            Focus::Raid => vec![Tag::T1],
            Focus::Both => vec![Tag::Route, Tag::T1],
        };
        let effective_stages =
            engine::protocol::normalize_stages_for_class(&parsed.class_token, &raw_stages);

        self.weekly_plan_error = None;
        self.weekly_plan_running_kind = Some(kind);
        self.sim_ui.sim_progress = Some(SimProgress {
            stage_idx: 1,
            stage_total: effective_stages.len().max(1),
            stage_label: format!(
                "{} ({})",
                kind.label(),
                effective_stages
                    .first()
                    .map(|t| t.long())
                    .unwrap_or("Dungeon Route")
            ),
            elapsed_secs: 0,
            log_tail: Vec::new(),
        });
        let req = WeeklyPlanSimRequest {
            simc_bin,
            root,
            app_data: self.app_data.clone(),
            parsed,
            char_key,
            kind,
            focus: self.focus,
            loot_spec,
            simc_version,
            vault_items,
            upgrade_catalog: self.upgrade_catalog.clone(),
            catalog: None,
            reload: self.reload.clone(),
        };
        let wake_ctx = ctx.clone();
        self.sim_job
            .set(sim_runner::start_weekly_plan_sim(req, move || {
                wake_ctx.request_repaint();
            }));
    }

    /// Launches a Droptimizer run from Weekly Plan under the character's effective loot spec (`DN2`)
    /// and active top-bar `focus`.
    pub fn try_start_droptimizer_from_weekly_plan(&mut self, ctx: &egui::Context) {
        if self.install_in_progress || self.sim_job.is_active() {
            return;
        }
        self.sim_ui.refresh_parsed_simc();
        let Some(simc_bin) = self.simc_binary_fresh() else {
            self.weekly_plan_error = Some(InlineError {
                message: copy::ERR_MISSING_SIMC.into(),
                details: None,
                kind: ErrorKind::MissingSimc,
            });
            return;
        };
        let parsed = match &self.sim_ui.parsed_cache {
            Some(Ok(p)) => p.clone(),
            _ => {
                self.weekly_plan_error = Some(InlineError {
                    message: copy::ERR_INVALID_SIMC.into(),
                    details: None,
                    kind: ErrorKind::SimProcess,
                });
                return;
            }
        };
        if let engine::simc_profile::SpecSimSupport::UnsupportedHealer {
            spec_display,
            message,
        } = engine::simc_profile::check_spec_sim_support(&parsed)
        {
            self.weekly_plan_error = Some(InlineError {
                message,
                details: Some(format!(
                    "Unsupported healer spec blocked pre-flight: {spec_display}"
                )),
                kind: ErrorKind::SimProcess,
            });
            return;
        }
        let Some(root) = self.root.clone() else {
            return;
        };
        let raw_stages = match self.focus {
            Focus::MPlus => vec![Tag::Route],
            Focus::Raid => vec![Tag::T1],
            Focus::Both => vec![Tag::Route, Tag::T1],
        };
        let effective_stages =
            engine::protocol::normalize_stages_for_class(&parsed.class_token, &raw_stages);
        let eff_loot = self.effective_loot_spec(&parsed);

        self.weekly_plan_error = None;
        self.weekly_plan_running_kind = None;
        self.sim_ui.local_error = None;
        self.sim_ui.sim_progress = Some(SimProgress {
            stage_idx: 1,
            stage_total: effective_stages.len().max(1),
            stage_label: effective_stages
                .first()
                .map(|t| t.long().to_string())
                .unwrap_or_else(|| "Dungeon Route".into()),
            elapsed_secs: 0,
            log_tail: Vec::new(),
        });
        let req = SimRequest {
            simc_bin,
            root,
            parsed,
            sim_type: engine::protocol::SimType::Droptimizer,
            drop_ilvl: Some(self.sim_ui.drop_ilvl),
            loot_spec_override: Some(eff_loot),
            stages: effective_stages,
            catalog: None,
            reload: self.reload.clone(),
        };
        let wake_ctx = ctx.clone();
        self.sim_job.set(sim_runner::start_local_sim(req, move || {
            wake_ctx.request_repaint();
        }));
    }

    pub fn save_settings(&mut self) {
        if let Err(e) = self.settings.save(&self.app_data) {
            self.pending_toast = Some((format!("Could not save settings: {e}"), false));
        }
    }

    pub fn dismiss_setup_banner(&mut self) {
        self.settings.setup_banner_dismissed = true;
        self.save_settings();
    }

    pub fn dismiss_setup_error(&mut self) {
        self.sim_ui.setup_error = None;
    }

    pub fn set_setup_expanded(&mut self, expanded: bool) {
        self.sim_ui.setup_expanded = Some(expanded);
    }

    pub fn open_setup_for_raidbots_download(&mut self, ctx: &egui::Context) {
        if self.install_in_progress {
            return;
        }
        self.tab = Tab::Sim;
        self.sim_ui.setup_expanded = Some(true);
        self.begin_raidbots_download(ctx);
    }

    /// Returns the detected `simc` binary path using the ~1 s throttled readiness probe.
    pub fn simc_binary(&self) -> Option<PathBuf> {
        let path = &self.detected_simc.as_ref()?.path;
        self.readiness.probe_simc(path, false).then(|| path.clone())
    }

    /// Intentionally uncached pre-launch existence check so starting a sim always verifies the
    /// binary on disk (never throttled).
    pub fn simc_binary_fresh(&self) -> Option<PathBuf> {
        let path = &self.detected_simc.as_ref()?.path;
        self.readiness.probe_simc(path, true).then(|| path.clone())
    }

    pub fn simc_ready(&self) -> bool {
        self.simc_binary().is_some()
    }

    /// Returns the pending unverified `simc` candidate path if it exists on disk, cached behind
    /// the ~1 s throttled readiness probe (zero uncached UI-thread `stat()` calls).
    pub fn pending_simc_candidate_ready(&self) -> Option<PathBuf> {
        let path = self.pending_simc_candidate.as_ref()?;
        self.readiness.probe_candidate(path).then(|| path.clone())
    }

    /// Returns whether Raidbots static files are available, using the ~1 s throttled readiness
    /// probe whenever the background model snapshot has not yet reported them loaded.
    pub fn raidbots_files_ready(&self) -> bool {
        if self.raidbots {
            return true;
        }
        self.root
            .as_deref()
            .is_some_and(|root| self.readiness.probe_raidbots(root).0)
    }

    pub fn is_downloading(&self) -> bool {
        self.data_job.is_active()
    }

    pub fn is_sim_running(&self) -> bool {
        self.sim_job.is_active()
    }

    pub fn is_simc_busy(&self) -> bool {
        self.simc_job.is_active()
    }

    pub fn is_import_busy(&self) -> bool {
        self.import_job.is_active()
    }

    /// Returns a human-readable description of any active background job that blocks in-app
    /// update installation (locked D3 guard covering all 4 job slots).
    pub fn active_update_blocking_job(&self) -> Option<&'static str> {
        if self.sim_job.is_active() {
            Some("a local simulation")
        } else if self.import_job.is_active() {
            Some("a Raidbots/JSON import")
        } else if self.simc_job.is_active() {
            Some("a SimulationCraft check")
        } else if self.data_job.is_active() {
            Some("a Raidbots data download")
        } else {
            None
        }
    }

    pub fn has_active_blocking_jobs(&self) -> bool {
        self.active_update_blocking_job().is_some()
    }

    pub fn can_install_update_now(&self) -> bool {
        !self.install_in_progress && !self.has_active_blocking_jobs()
    }

    /// Builds the canonical `SelfUpdateConfig` using resolved `app_data` (`D4`) and absolutized
    /// `--root` relaunch arguments (never forwarding `--shot`).
    pub fn self_update_config(&self) -> SelfUpdateConfig {
        updater::build_self_update_config(self.app_data.clone(), self.args.root.as_deref())
    }

    pub fn simc_component_state(&self) -> SimcState {
        if self.sim_ui.checking_simc {
            return SimcState::Checking;
        }
        if let Some(d) = &self.detected_simc
            && self.readiness.probe_simc(&d.path, false)
        {
            return SimcState::Ready {
                version: d.version.clone(),
                path: d.path.clone(),
                is_custom: d.is_custom,
            };
        }
        if let Some(p) = self.pending_simc_candidate_ready() {
            return SimcState::Unverified { path: p };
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
            let root = self.root.as_deref()?;
            self.readiness.probe_raidbots(root).1
        });
        DataState::Ready(date)
    }

    pub fn begin_raidbots_download(&mut self, ctx: &egui::Context) {
        if self.install_in_progress || self.data_job.is_active() {
            return;
        }
        let Some(root) = self.root.clone() else {
            return;
        };
        self.sim_ui.setup_error = None;
        self.sim_ui.download_progress = Some(DownloadProgress {
            stage: copy::STATUS_DOWNLOADING.into(),
            done: 0,
            total: None,
        });
        self.data_job
            .set(engine_mgr::start_raidbots_data_download(root, ctx.clone()));
    }

    pub fn cancel_download(&mut self) {
        self.data_job.cancel();
        self.sim_ui.download_progress = None;
    }

    pub fn begin_simc_scan(&mut self, ctx: &egui::Context, user_triggered: bool) {
        if self.install_in_progress || self.simc_job.is_active() {
            return;
        }
        if user_triggered {
            self.sim_ui.setup_error = None;
        }
        self.sim_ui.checking_simc = true;
        self.simc_job.set(engine_mgr::start_simc_scan(
            self.settings.custom_simc_path.clone(),
            user_triggered,
            ctx.clone(),
        ));
    }

    pub fn verify_simc_candidate(&mut self, path: PathBuf, ctx: &egui::Context) {
        if self.install_in_progress || self.simc_job.is_active() {
            return;
        }
        self.sim_ui.setup_error = None;
        self.sim_ui.checking_simc = true;
        self.simc_job
            .set(engine_mgr::start_verify_simc_binary(path, ctx.clone()));
    }

    pub fn reset_custom_simc(&mut self, ctx: &egui::Context) {
        if self.install_in_progress {
            return;
        }
        self.simc_job.cancel();
        self.settings.custom_simc_path = None;
        self.save_settings();
        self.detected_simc = None;
        self.pending_simc_candidate = None;
        self.readiness.invalidate_simc();
        self.sim_ui.checking_simc = true;
        self.simc_job
            .set(engine_mgr::start_startup_simc_check(None, ctx.clone()));
    }

    pub fn try_start_local_sim(&mut self, ctx: &egui::Context) {
        if self.install_in_progress || self.sim_job.is_active() {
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
        if let engine::simc_profile::SpecSimSupport::UnsupportedHealer {
            spec_display,
            message,
        } = engine::simc_profile::check_spec_sim_support(&parsed)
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
        let Some(root) = self.root.clone() else {
            return;
        };
        let effective_stages =
            engine::protocol::normalize_stages_for_class(&parsed.class_token, &self.sim_ui.stages);
        self.weekly_plan_running_kind = None;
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
        let loot_spec_override = self.weekly_plan_char_key().and_then(|k| {
            self.weekly_plan_store
                .characters
                .get(&k)
                .and_then(|c| c.loot_spec_override.clone())
        });
        let req = SimRequest {
            simc_bin,
            root,
            parsed,
            sim_type: self.sim_ui.sim_type,
            drop_ilvl: (self.sim_ui.sim_type == engine::protocol::SimType::Droptimizer)
                .then_some(self.sim_ui.drop_ilvl),
            loot_spec_override,
            stages: effective_stages,
            catalog: None,
            reload: self.reload.clone(),
        };
        let wake_ctx = ctx.clone();
        self.sim_job.set(sim_runner::start_local_sim(req, move || {
            wake_ctx.request_repaint();
        }));
    }

    pub fn cancel_local_sim(&mut self) {
        self.sim_job.cancel();
        self.sim_ui.sim_progress = None;
        self.weekly_plan_running_kind = None;
        self.pending_toast = Some((copy::ERR_CANCELLED.into(), false));
    }

    pub fn cancel_import(&mut self) {
        self.import_job.cancel();
        self.sim_ui.importing_url = false;
        self.sim_ui.importing_local = false;
        self.pending_toast = Some(("Import cancelled.".into(), false));
    }

    pub fn try_start_raidbots_import(&mut self, ctx: &egui::Context) {
        if self.install_in_progress || self.import_job.is_active() {
            return;
        }
        let Some(root) = self.root.clone() else {
            return;
        };
        let shared_catalog = self
            .reload
            .as_ref()
            .and_then(ReloadHandle::raidbots_catalog);
        self.sim_ui.import_error = None;
        self.sim_ui.importing_url = true;
        self.import_job
            .set(raidbots_import::start_raidbots_url_import(
                self.sim_ui.raidbots_url.clone(),
                root,
                shared_catalog,
                ctx.clone(),
            ));
    }

    pub fn start_local_json_import_path(&mut self, path: PathBuf, ctx: &egui::Context) {
        if self.install_in_progress || self.import_job.is_active() {
            return;
        }
        let Some(root) = self.root.clone() else {
            return;
        };
        let shared_catalog = self
            .reload
            .as_ref()
            .and_then(ReloadHandle::raidbots_catalog);
        self.sim_ui.import_error = None;
        self.sim_ui.importing_local = true;
        self.import_job
            .set(raidbots_import::start_local_json_import(
                path,
                root,
                shared_catalog,
                ctx.clone(),
            ));
    }

    pub fn check_for_updates_manual(&mut self, ctx: &egui::Context) {
        if self.install_in_progress {
            return;
        }
        self.updater.start_check(true, ctx);
    }

    pub fn start_update_download(&mut self, ctx: &egui::Context) {
        if self.install_in_progress {
            return;
        }
        let cfg = self.self_update_config();
        self.updater.start_download(cfg, ctx);
    }

    /// Synchronously applies a verified staged update in the locked `SU-F3` order:
    /// 1. Assert all 4 job slots idle and set `install_in_progress = true` + `Installing` phase.
    /// 2. Re-hash, validate, swap (primary + sibling `simcoach.exe` on Windows / `.app` on macOS),
    ///    and spawn the relaunched binary preserving absolutized `--root` (never `--shot`).
    /// 3. On any failure before close, clear `install_in_progress = false`, re-enable job starters,
    ///    and transition to `Error` (preserving exact `RollbackFailed` restore paths).
    ///
    /// Latches `install_in_progress`, switches phase to `Installing`, and queues the staged update
    /// so the UI can paint `"Installing…"` for one frame before executing the synchronous swap.
    pub fn begin_deferred_install(&mut self) -> Result<(), SelfUpdateError> {
        if self.install_in_progress {
            return Err(SelfUpdateError::SwapFailed(
                "an update installation is already in progress".to_string(),
            ));
        }
        if let Some(job_desc) = self.active_update_blocking_job() {
            return Err(SelfUpdateError::SwapFailed(format!(
                "cannot install while {job_desc} is running"
            )));
        }
        let (release, staged) = match &self.updater.phase {
            UpdatePhase::ReadyToInstall { release, staged } => (release.clone(), staged.clone()),
            _ => {
                return Err(SelfUpdateError::SwapFailed(
                    "no verified update is ready to install".to_string(),
                ));
            }
        };

        // 1. Latch install state BEFORE swap/spawn so every job starter refuses new starts.
        self.install_in_progress = true;
        self.updater.phase = UpdatePhase::Installing { release };
        self.updater.pending_install = Some(crate::updater::PendingInstall {
            staged,
            painted_once: false,
        });
        Ok(())
    }

    /// Completes a previously latched deferred install by executing re-hash + swap + spawn.
    #[allow(clippy::too_many_arguments)]
    pub fn finish_deferred_install_with(
        &mut self,
        platform: TargetPlatform,
        pid: u32,
        cwd: Option<&Path>,
        retry: RetryPolicy,
        files: &dyn FileOps,
        extractor: &dyn Extractor,
        launcher: &dyn Launcher,
    ) -> Result<(), SelfUpdateError> {
        let Some(pending) = self.updater.pending_install.take() else {
            return Err(SelfUpdateError::SwapFailed(
                "no deferred update installation is pending".to_string(),
            ));
        };

        // 2. Assert all 4 job slots idle under the latch, then execute re-hash + swap + spawn.
        debug_assert!(!self.has_active_blocking_jobs());
        let config = self.self_update_config();
        match self_update::apply_staged_update_with(
            &config,
            platform,
            &pending.staged,
            pid,
            cwd,
            retry,
            files,
            extractor,
            launcher,
        ) {
            Ok(()) => Ok(()),
            Err(err) => {
                // 3. Rollback already ran inside apply_staged_update_with; release latch and keep running.
                self.install_in_progress = false;
                self.updater.phase = UpdatePhase::Error {
                    message: err.user_message(),
                    details: Some(format!("{err:?}")),
                    kind: UpdateErrorKind::DownloadOrInstall,
                    retryable: err.is_retryable(),
                };
                Err(err)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[cfg(test)]
    pub fn install_staged_update_with(
        &mut self,
        platform: TargetPlatform,
        pid: u32,
        cwd: Option<&Path>,
        retry: RetryPolicy,
        files: &dyn FileOps,
        extractor: &dyn Extractor,
        launcher: &dyn Launcher,
    ) -> Result<(), SelfUpdateError> {
        self.begin_deferred_install()?;
        self.finish_deferred_install_with(platform, pid, cwd, retry, files, extractor, launcher)
    }

    pub fn poll(&mut self) {
        // 1. Poll background model snapshots
        let mut got_snapshot = false;
        if let Some(rx) = &self.rx {
            while let Ok(m) = rx.try_recv() {
                match m {
                    Msg::Snapshot(s) => {
                        let prev_char_key = self.chars.get(self.char_idx).map(|c| c.key.clone());
                        self.chars = s.chars;
                        self.raidbots = s.raidbots;
                        self.has_bonuses = s.has_bonuses;
                        self.upgrade_catalog = s.upgrade_catalog;
                        for (k, v) in s.weekly_plan_results {
                            self.weekly_plan_results.insert(k, v);
                        }
                        self.loaded = true;
                        self.char_idx = prev_char_key
                            .as_deref()
                            .and_then(|k| self.chars.iter().position(|c| c.key == k))
                            .unwrap_or(0);
                        self.snapshot_gen = self.snapshot_gen.wrapping_add(1);
                        self.targets.retain(|k, _| self.manual_targets.contains(k));
                        self.ksl_cache = None;
                        self.farm_cache = None;
                        self.readiness.invalidate_raidbots();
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
        let mut simc_save_settings = false;
        let mut simc_job = std::mem::take(&mut self.simc_job);
        simc_job.poll_with(|ev| match ev {
            JobEvent::Msg(SimcMsg::StartupDone { outcome }) => {
                self.sim_ui.checking_simc = false;
                self.readiness.invalidate_simc();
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
                true
            }
            JobEvent::Msg(SimcMsg::ScanDone {
                detected,
                user_triggered,
            }) => {
                self.sim_ui.checking_simc = false;
                self.readiness.invalidate_simc();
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
                                "SimulationCraft not found — install it or browse to simc".into(),
                                false,
                            ));
                        }
                    }
                }
                true
            }
            JobEvent::Msg(SimcMsg::VerifyDone { result }) => {
                self.sim_ui.checking_simc = false;
                self.readiness.invalidate_simc();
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
                true
            }
            JobEvent::Msg(SimcMsg::Cancelled) => {
                self.sim_ui.checking_simc = false;
                true
            }
            JobEvent::Disconnected => {
                self.sim_ui.checking_simc = false;
                self.sim_ui.setup_error = Some(InlineError {
                    message:
                        "SimulationCraft check stopped unexpectedly. Click Re-scan to try again."
                            .into(),
                    details: Some(
                        "simc worker channel disconnected before returning a result".into(),
                    ),
                    kind: ErrorKind::MissingSimc,
                });
                true
            }
        });
        self.simc_job = simc_job;
        if simc_save_settings {
            self.save_settings();
        }

        // 2b. Poll Raidbots static item data HTTPS downloader
        let mut data_save_settings = false;
        let mut data_job = std::mem::take(&mut self.data_job);
        data_job.poll_with(|ev| match ev {
            JobEvent::Msg(EngineMsg::Progress { stage, done, total }) => {
                self.sim_ui.download_progress = Some(DownloadProgress { stage, done, total });
                false
            }
            JobEvent::Msg(EngineMsg::DownloadDone { raidbots_date }) => {
                self.sim_ui.download_progress = None;
                self.sim_ui.setup_error = None;
                self.settings.raidbots_date = Some(raidbots_date);
                self.readiness.invalidate_raidbots();
                data_save_settings = true;
                if let Some(r) = &self.reload {
                    r.trigger(true);
                }
                if self.simc_ready() && self.raidbots_files_ready() {
                    self.sim_ui.setup_expanded = Some(false);
                }
                self.pending_toast = Some(("Raidbots item data ready".into(), false));
                true
            }
            JobEvent::Msg(EngineMsg::Failed { message, details }) => {
                self.sim_ui.download_progress = None;
                self.sim_ui.setup_error = Some(InlineError {
                    message,
                    details: Some(details),
                    kind: ErrorKind::Download,
                });
                true
            }
            JobEvent::Msg(EngineMsg::Cancelled) => {
                self.sim_ui.download_progress = None;
                true
            }
            JobEvent::Disconnected => {
                self.sim_ui.download_progress = None;
                self.sim_ui.setup_error = Some(InlineError {
                    message: copy::ERR_DOWNLOAD_INTERRUPTED.into(),
                    details: Some("Raidbots download worker disconnected unexpectedly".into()),
                    kind: ErrorKind::Download,
                });
                true
            }
        });
        self.data_job = data_job;
        if data_save_settings {
            self.save_settings();
        }

        // 3. Poll local sim runner
        let mut sim_job = std::mem::take(&mut self.sim_job);
        sim_job.poll_with(|ev| match ev {
            JobEvent::Msg(SimMsg::Progress {
                stage_idx,
                stage_total,
                stage_label,
                elapsed_secs,
                log_tail,
            }) => {
                self.sim_ui.sim_progress = Some(SimProgress {
                    stage_idx,
                    stage_total,
                    stage_label,
                    elapsed_secs,
                    log_tail,
                });
                false
            }
            JobEvent::Msg(SimMsg::Completed {
                char_key,
                run_id,
                player,
                warning,
            }) => {
                self.sim_ui.sim_progress = None;
                self.sim_ui.local_error = None;
                self.weekly_plan_running_kind = None;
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
                true
            }
            JobEvent::Msg(SimMsg::WeeklyPlanCompleted {
                kind,
                char_key,
                result,
            }) => {
                self.sim_ui.sim_progress = None;
                self.weekly_plan_running_kind = None;
                self.weekly_plan_error = None;
                self.weekly_plan_results.insert((char_key, kind), result);
                self.pending_toast = Some((format!("{} sim complete", kind.label()), false));
                true
            }
            JobEvent::Msg(SimMsg::Cancelled) => {
                self.sim_ui.sim_progress = None;
                self.weekly_plan_running_kind = None;
                self.pending_toast = Some((copy::ERR_CANCELLED.into(), false));
                true
            }
            JobEvent::Msg(SimMsg::Failed { message, details }) => {
                self.sim_ui.sim_progress = None;
                let err = InlineError {
                    message,
                    details: Some(details),
                    kind: ErrorKind::SimProcess,
                };
                if self.weekly_plan_running_kind.take().is_some() {
                    self.weekly_plan_error = Some(err);
                } else {
                    self.sim_ui.local_error = Some(err);
                }
                true
            }
            JobEvent::Disconnected => {
                self.sim_ui.sim_progress = None;
                let err = InlineError {
                    message: copy::ERR_SIM_PROCESS.into(),
                    details: Some("local sim worker disconnected unexpectedly".into()),
                    kind: ErrorKind::SimProcess,
                };
                if self.weekly_plan_running_kind.take().is_some() {
                    self.weekly_plan_error = Some(err);
                } else {
                    self.sim_ui.local_error = Some(err);
                }
                true
            }
        });
        self.sim_job = sim_job;

        // 4. Poll Raidbots URL / local JSON importer
        let mut import_job = std::mem::take(&mut self.import_job);
        import_job.poll_with(|ev| match ev {
            JobEvent::Msg(ImportMsg::Done(res)) => {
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
                true
            }
            JobEvent::Msg(ImportMsg::Failed {
                message,
                details,
                is_local,
            }) => {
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
                true
            }
            JobEvent::Msg(ImportMsg::Cancelled) => {
                self.sim_ui.importing_url = false;
                self.sim_ui.importing_local = false;
                true
            }
            JobEvent::Disconnected => {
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
                true
            }
        });
        self.import_job = import_job;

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
            if self.args.tab.is_none() && self.chars.is_empty() && self.tab != Tab::WeeklyPlan {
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
        let run_kind = self.chars[ci].find(&pending.run_id).map(|r| r.report.kind);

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
                format!(
                    "Sim ready — {}{top_gain_txt}\n{}",
                    pending.player, warn.summary
                )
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
            Some(SourceKind::Raid) => ("RAID", INK2, false),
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
    engine::wow::class_from_spec_text(spec)
        .map(|c| readable_class_color(c.display))
        .unwrap_or(INK)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let mut ws = WorkspaceState {
            focus: Focus::Raid,
            ..Default::default()
        };
        ws.chars.push(CharData {
            key: "rogue/subtlety_nemreaper".into(),
            dir: PathBuf::new(),
            runs: vec![Arc::new(RunData {
                run,
                report,
                droptimizer_info: None,
            })],
        });

        let (s1, n1) = ws.ksl().unwrap();
        assert_eq!(n1, 2);
        assert_eq!(ws.ksl_rebuilds, 1);

        let (s2, n2) = ws.ksl().unwrap();
        assert_eq!(s1, s2);
        assert_eq!(n2, 2);
        assert_eq!(ws.ksl_rebuilds, 1);

        ws.toggle_target(158367);
        let (s3, n3) = ws.ksl().unwrap();
        assert_eq!(n3, 1);
        assert_ne!(s1, s3);
        assert_eq!(ws.ksl_rebuilds, 2);

        let (s4, _) = ws.ksl().unwrap();
        assert_eq!(s3, s4);
        assert_eq!(ws.ksl_rebuilds, 2);
    }

    #[test]
    fn s11_disconnected_worker_channels_clear_jobs_and_surface_errors() {
        use std::sync::atomic::AtomicBool;
        use std::sync::mpsc::channel;

        let mut ws = WorkspaceState::default();

        let (tx_simc, rx_simc) = channel::<SimcMsg>();
        drop(tx_simc);
        ws.sim_ui.checking_simc = true;
        ws.simc_job.set(SimcJobHandle {
            rx: rx_simc,
            cancel: Arc::new(AtomicBool::new(false)),
        });

        let (tx_data, rx_data) = channel::<EngineMsg>();
        drop(tx_data);
        ws.sim_ui.download_progress = Some(DownloadProgress {
            stage: "Downloading".into(),
            done: 10,
            total: Some(100),
        });
        ws.data_job.set(EngineJobHandle {
            rx: rx_data,
            cancel: Arc::new(AtomicBool::new(false)),
        });

        let (tx_sim, rx_sim) = channel::<SimMsg>();
        drop(tx_sim);
        ws.sim_ui.sim_progress = Some(SimProgress {
            stage_idx: 1,
            stage_total: 1,
            stage_label: "1 Target".into(),
            elapsed_secs: 5,
            log_tail: Vec::new(),
        });
        ws.sim_job.set(SimJobHandle::from_rx_for_test(rx_sim));

        let (tx_imp, rx_imp) = channel::<ImportMsg>();
        drop(tx_imp);
        ws.sim_ui.importing_url = true;
        let (imp_handle, _) = ImportJobHandle::from_rx_for_test(rx_imp);
        ws.import_job.set(imp_handle);

        ws.poll();

        assert!(!ws.simc_job.is_active());
        assert!(!ws.sim_ui.checking_simc);
        assert!(!ws.data_job.is_active());
        assert!(ws.sim_ui.download_progress.is_none());
        assert!(ws.sim_ui.setup_error.is_some());

        assert!(!ws.sim_job.is_active());
        assert!(ws.sim_ui.sim_progress.is_none());
        assert!(ws.sim_ui.local_error.is_some());

        assert!(!ws.import_job.is_active());
        assert!(!ws.sim_ui.importing_url);
        assert!(ws.sim_ui.import_error.is_some());

        let (_tx_imp2, rx_imp2) = channel::<ImportMsg>();
        let (imp_handle2, cancel_flag) = ImportJobHandle::from_rx_for_test(rx_imp2);
        ws.import_job.set(imp_handle2);
        ws.sim_ui.importing_url = true;
        ws.cancel_import();
        assert!(cancel_flag.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!ws.import_job.is_active());
        assert!(!ws.sim_ui.importing_url);
        assert!(!ws.sim_ui.importing_local);
    }

    #[test]
    fn f1_focus_change_refreshes_untouched_ksl_defaults_and_preserves_manual_picks() {
        use engine::items::{ItemDb, ItemInfo, SourceKind};
        use engine::rank::{Context, Inputs};
        use engine::runs::Run;
        use engine::simc_json::parse_stage;
        use std::collections::BTreeMap;
        use std::time::SystemTime;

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
        let mut ws = WorkspaceState::default();
        ws.chars.push(CharData {
            key: "rogue/sub".into(),
            dir: PathBuf::new(),
            runs: vec![Arc::new(RunData {
                run,
                report,
                droptimizer_info: None,
            })],
        });

        assert_eq!(ws.target_ids(), BTreeSet::from([158367]));
        ws.set_focus(Focus::Raid);
        assert_eq!(ws.target_ids(), BTreeSet::from([158366]));

        ws.toggle_target(158367);
        assert_eq!(ws.target_ids(), BTreeSet::from([158366, 158367]));
        ws.set_focus(Focus::MPlus);
        assert_eq!(ws.target_ids(), BTreeSet::from([158366, 158367]));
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
        stages.insert(Tag::T1, make_stage(1, 105950.0));
        stages.insert(Tag::T5, make_stage(5, 97590.0));
        stages.insert(Tag::T8, make_stage(8, 98410.0));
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
        assert_eq!(cols(&rep), vec![Tag::T1, Tag::T5, Tag::T8]);
        assert_eq!(focus_tag(&rep, Focus::MPlus), Some(Tag::T5));
        assert_eq!(
            focus_delta(&rep.rows[0], &rep, Focus::MPlus).map(|d| d.pct),
            rep.rows[0].deltas.get(&Tag::T5).map(|d| d.pct)
        );
        let fd = focus_delta(&rep.rows[0], &rep, Focus::Both).unwrap();
        assert!(fd.pct > 1.5 && fd.pct < 2.5);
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
        let mut ws = WorkspaceState {
            rx: Some(rx),
            chars: vec![make_char("hunter/mm_b"), make_char("rogue/sub_c")],
            char_idx: 1,
            ..Default::default()
        };

        tx.send(Msg::Snapshot(model::Snapshot {
            chars: vec![
                make_char("deathknight/frost_a"),
                make_char("hunter/mm_b"),
                make_char("rogue/sub_c"),
            ],
            raidbots: true,
            has_bonuses: false,
            upgrade_catalog: None,
            weekly_plan_results: BTreeMap::new(),
        }))
        .unwrap();
        ws.poll();
        assert_eq!(ws.char_idx, 2);
        assert_eq!(ws.cur().unwrap().key, "rogue/sub_c");

        tx.send(Msg::Snapshot(model::Snapshot {
            chars: vec![make_char("deathknight/frost_a"), make_char("rogue/sub_c")],
            raidbots: true,
            has_bonuses: false,
            upgrade_catalog: None,
            weekly_plan_results: BTreeMap::new(),
        }))
        .unwrap();
        ws.poll();
        assert_eq!(ws.char_idx, 1);
        assert_eq!(ws.cur().unwrap().key, "rogue/sub_c");

        tx.send(Msg::Snapshot(model::Snapshot {
            chars: vec![make_char("deathknight/frost_a"), make_char("hunter/mm_b")],
            raidbots: true,
            has_bonuses: false,
            upgrade_catalog: None,
            weekly_plan_results: BTreeMap::new(),
        }))
        .unwrap();
        ws.poll();
        assert_eq!(ws.char_idx, 0);
        assert_eq!(ws.cur().unwrap().key, "deathknight/frost_a");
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
        let mut ws = WorkspaceState::default();
        ws.sim_job.set(SimJobHandle::from_rx_for_test(rx_sim));
        ws.rx = Some(rx_snap);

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
        ws.poll();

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
        tx_snap
            .send(Msg::Snapshot(model::Snapshot {
                chars: vec![CharData {
                    key: "rogue/subtlety_nem".into(),
                    dir: PathBuf::new(),
                    runs: vec![Arc::new(RunData {
                        run,
                        report,
                        droptimizer_info: None,
                    })],
                }],
                raidbots: true,
                has_bonuses: false,
                upgrade_catalog: None,
                weekly_plan_results: BTreeMap::new(),
            }))
            .unwrap();
        ws.poll();

        let (toast_txt, is_warn) = ws
            .pending_toast
            .as_ref()
            .expect("warning toast expected after Pass 2 fallback");
        assert!(*is_warn);
        assert!(toast_txt.contains("Top Gear Pass 2"));
        assert!(toast_txt.contains("exited with code 42"));
    }

    #[test]
    fn p2_4_and_p2_5_refocus_farm_cache_and_zero_uncached_stats_across_all_three_readiness_paths() {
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
                &Context {
                    db: &db,
                    inputs: &inputs,
                },
                Focus::MPlus,
            );
            Arc::new(RunData {
                run,
                report,
                droptimizer_info: None,
            })
        };

        let mut ws = WorkspaceState::default();
        let c0_run = make_run("r0");
        let c1_run = make_run("r1");
        let c1_orig = Arc::clone(&c1_run);
        ws.chars = vec![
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
        ws.set_focus(Focus::Raid);
        assert_eq!(ws.chars[0].runs[0].report.focus, Focus::Raid);
        assert!(Arc::ptr_eq(&ws.chars[1].runs[0], &c1_orig));
        assert_eq!(ws.chars[1].runs[0].report.focus, Focus::MPlus);
        ws.select_char(1);
        assert_eq!(ws.chars[1].runs[0].report.focus, Focus::Raid);

        // 2. P2-5a: farm_sources_for_gear caches by (character, run, focus, snapshot_gen).
        let f1 = ws.farm_sources_for_gear();
        let f2 = ws.farm_sources_for_gear();
        assert!(Arc::ptr_eq(&f1, &f2));
        assert_eq!(ws.farm_rebuilds, 1);
        ws.set_focus(Focus::MPlus);
        let f3 = ws.farm_sources_for_gear();
        assert!(!Arc::ptr_eq(&f1, &f3));
        assert_eq!(ws.farm_rebuilds, 2);

        // 3. ReadinessProbe closes all 3 UI-thread stat() paths across repeated frames while
        //    preserving uncached pre-launch `simc_binary_fresh()`.
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_readiness_probe_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let rb_dir = base.join("shared").join("raidbots");
        std::fs::create_dir_all(&rb_dir).unwrap();
        let simc_bin = base.join("simc.bin");
        let cand_bin = base.join("candidate_simc.bin");
        std::fs::write(&simc_bin, b"simc").unwrap();
        std::fs::write(&cand_bin, b"cand").unwrap();
        std::fs::write(rb_dir.join("rb_instances.json"), b"[]").unwrap();
        let eq_path = rb_dir.join("rb_equippable-items.json");
        std::fs::write(&eq_path, b"[]").unwrap();
        // Set a deterministic historical mtime so we can detect any uncached stat bypass below.
        let old_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_736_942_400); // 2025-01-15
        {
            let f = std::fs::OpenOptions::new()
                .write(true)
                .open(&eq_path)
                .unwrap();
            f.set_modified(old_time).unwrap();
        }

        ws.root = Some(base.clone());
        ws.raidbots = false; // forces disk probe path #1 (`raidbots_files_ready`)
        ws.settings.raidbots_date = None; // forces mtime date path #3 (`raidbots_component_state`)
        ws.detected_simc = Some(DetectedSimc {
            path: simc_bin.clone(),
            version: Some("1210".into()),
            banner: "SimulationCraft 1210".into(),
            is_custom: true,
        });
        ws.pending_simc_candidate = Some(cand_bin.clone());

        // Simulate 10 consecutive UI draw frames calling every readiness accessor.
        let mut initial_rb_date = None;
        for _ in 0..10 {
            assert!(ws.simc_ready());
            assert!(ws.pending_simc_candidate_ready().is_some());
            assert!(ws.raidbots_files_ready());
            match ws.raidbots_component_state() {
                DataState::Ready(Some(d)) => {
                    initial_rb_date = Some(d);
                }
                other => panic!("expected DataState::Ready(Some(_)), got {other:?}"),
            }
            assert!(matches!(ws.simc_component_state(), SimcState::Ready { .. }));
        }
        let initial_rb_date = initial_rb_date.unwrap();
        assert_eq!(initial_rb_date, "2025-01-15");
        assert_eq!(
            ws.readiness.probe_counts(),
            (1, 1, 1),
            "repeated frames within 1s must perform exactly 1 stat per readiness path (0 uncached repeats)"
        );

        // Behavioral cache-hit proof: change rb_equippable-items.json mtime on disk within the
        // 1s TTL window; `raidbots_component_state()` must still return the cached date instead
        // of hitting `fs::metadata` directly on the UI thread!
        let new_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_780_315_200); // 2026-06-01
        {
            let f = std::fs::OpenOptions::new()
                .write(true)
                .open(&eq_path)
                .unwrap();
            f.set_modified(new_time).unwrap();
        }
        assert_eq!(
            ws.raidbots_component_state(),
            DataState::Ready(Some("2025-01-15".into())),
            "raidbots_component_state() must serve cached mtime date within TTL instead of bypassing ReadinessProbe"
        );
        assert_eq!(ws.readiness.probe_counts(), (1, 1, 1));

        // Pre-launch `simc_binary_fresh()` must remain unthrottled and see disk changes immediately.
        assert!(ws.simc_binary_fresh().is_some());
        assert_eq!(
            ws.readiness.probe_counts(),
            (2, 1, 1),
            "simc_binary_fresh must force an uncached disk check"
        );
        std::fs::remove_file(&simc_bin).unwrap();
        assert!(
            ws.simc_ready(),
            "throttled simc_ready stays cached within 1s TTL"
        );
        assert!(
            ws.simc_binary_fresh().is_none(),
            "uncached simc_binary_fresh must immediately detect deleted binary pre-launch"
        );
        assert_eq!(ws.readiness.probe_counts(), (3, 1, 1));

        // Even when `detected_simc` is None and `simc_component_state()` checks `pending_simc_candidate`,
        // repeated frames stay cached at 1 candidate probe.
        ws.detected_simc = None;
        for _ in 0..5 {
            assert!(matches!(
                ws.simc_component_state(),
                SimcState::Unverified { .. }
            ));
        }
        assert_eq!(ws.readiness.probe_counts(), (3, 1, 1));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn t03_active_job_guard_install_latch_relaunch_and_d4_app_data_contract() {
        use crate::self_update::{
            RealExtractor, RealFileOps, RetryPolicy, SelfUpdateError, StagedUpdate, TargetPlatform,
        };
        use crate::updater::{ReleaseInfo, SemVer, UpdateErrorKind, UpdatePhase};
        use std::sync::atomic::AtomicBool;
        use std::sync::mpsc::channel;

        let base =
            std::env::temp_dir().join(format!("nem_sim_coach_t03_guard_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let sim_root = base.join("sim_root");
        let app_data_dir = base.join("app_data");
        std::fs::create_dir_all(&sim_root).unwrap();
        std::fs::create_dir_all(&app_data_dir).unwrap();

        let mut ws = WorkspaceState {
            root: Some(sim_root.clone()),
            app_data: app_data_dir.clone(),
            args: Args {
                root: Some(PathBuf::from("rel_workspace_root")),
                shot: Some(PathBuf::from("capture.png")),
                ..Default::default()
            },
            ..Default::default()
        };

        // D4: data_dir MUST be WorkspaceState.app_data, NOT --root; relaunch preserves absolutized
        // --root and never forwards --shot; companion list includes simcoach.exe.
        let cfg = ws.self_update_config();
        assert_eq!(cfg.data_dir, app_data_dir);
        assert_ne!(cfg.data_dir, sim_root);
        assert_eq!(cfg.windows_companion_exes, &["simcoach.exe"]);
        assert_eq!(cfg.relaunch_args.len(), 2);
        assert_eq!(cfg.relaunch_args[0], "--root");
        assert!(PathBuf::from(&cfg.relaunch_args[1]).is_absolute());
        assert!(PathBuf::from(&cfg.relaunch_args[1]).ends_with("rel_workspace_root"));
        assert!(!cfg.relaunch_args.iter().any(|a| a.contains("shot")));

        let sample_release = ReleaseInfo {
            version: SemVer::parse_strict("0.8.0").unwrap(),
            tag: "v0.8.0".into(),
            summary: "Self-updater".into(),
            assets: Vec::new(),
        };
        let staged = StagedUpdate {
            version: "0.8.0".into(),
            sha256_hex: "0".repeat(64),
            zip_path: base.join("missing.zip"),
            staging_dir: base.join("staging"),
            install_target: base.join("NemSimCoach.exe"),
            companions_to_swap: vec!["simcoach.exe".into()],
        };
        ws.updater.last_known_release = Some(sample_release.clone());
        ws.updater.phase = UpdatePhase::ReadyToInstall {
            release: sample_release.clone(),
            staged: staged.clone(),
        };

        struct DummyLauncher;
        impl Launcher for DummyLauncher {
            fn spawn_windows(
                &self,
                _exe_path: &Path,
                _args: &[String],
                _cwd: Option<&Path>,
            ) -> Result<(), SelfUpdateError> {
                Ok(())
            }
            fn open_macos_bundle(
                &self,
                _full_bundle_path: &Path,
                _args: &[String],
            ) -> Result<(), SelfUpdateError> {
                Ok(())
            }
        }

        // 1. Active-job guard blocks install for each of the 4 job slots individually.
        assert!(ws.can_install_update_now());

        let (_tx_sim, rx_sim) = channel::<SimMsg>();
        ws.sim_job.set(SimJobHandle::from_rx_for_test(rx_sim));
        assert!(!ws.can_install_update_now());
        assert!(ws.active_update_blocking_job().is_some());
        assert!(
            ws.install_staged_update_with(
                TargetPlatform::Windows,
                std::process::id(),
                None,
                RetryPolicy::production_swap(),
                &RealFileOps,
                &RealExtractor,
                &DummyLauncher,
            )
            .is_err()
        );
        assert!(!ws.install_in_progress);
        ws.sim_job.cancel();

        let (_tx_imp, rx_imp) = channel::<ImportMsg>();
        let (imp_h, _) = ImportJobHandle::from_rx_for_test(rx_imp);
        ws.import_job.set(imp_h);
        assert!(!ws.can_install_update_now());
        ws.import_job.cancel();

        let (_tx_simc, rx_simc) = channel::<SimcMsg>();
        ws.simc_job.set(SimcJobHandle {
            rx: rx_simc,
            cancel: Arc::new(AtomicBool::new(false)),
        });
        assert!(!ws.can_install_update_now());
        ws.simc_job.cancel();

        let (_tx_data, rx_data) = channel::<EngineMsg>();
        ws.data_job.set(EngineJobHandle {
            rx: rx_data,
            cancel: Arc::new(AtomicBool::new(false)),
        });
        assert!(!ws.can_install_update_now());
        ws.data_job.cancel();

        assert!(ws.can_install_update_now());

        // 2. While install_in_progress is latched, ALL 4 job starters + manual update check refuse new starts.
        let ctx = egui::Context::default();
        ws.install_in_progress = true;
        assert!(!ws.can_install_update_now());

        ws.try_start_local_sim(&ctx);
        assert!(!ws.sim_job.is_active());
        assert!(
            ws.sim_ui.local_error.is_none(),
            "latched try_start_local_sim must return early before validation/error"
        );

        ws.try_start_raidbots_import(&ctx);
        assert!(!ws.import_job.is_active());
        assert!(!ws.sim_ui.importing_url);

        ws.start_local_json_import_path(base.join("report.json"), &ctx);
        assert!(!ws.import_job.is_active());
        assert!(!ws.sim_ui.importing_local);

        ws.begin_simc_scan(&ctx, true);
        assert!(!ws.simc_job.is_active());
        assert!(!ws.sim_ui.checking_simc);

        ws.verify_simc_candidate(base.join("simc.exe"), &ctx);
        assert!(!ws.simc_job.is_active());
        assert!(!ws.sim_ui.checking_simc);

        ws.begin_raidbots_download(&ctx);
        assert!(!ws.data_job.is_active());
        assert!(ws.sim_ui.download_progress.is_none());

        let phase_before = ws.updater.phase.clone();
        ws.check_for_updates_manual(&ctx);
        assert_eq!(ws.updater.phase, phase_before);

        // 3. Simulated install failure (missing staged archive) clears latch, surfaces retryable Error, and re-enables starters.
        ws.install_in_progress = false;
        let err = ws
            .install_staged_update_with(
                TargetPlatform::Windows,
                std::process::id(),
                None,
                RetryPolicy {
                    max_attempts: 1,
                    base_delay: Duration::ZERO,
                    max_delay: Duration::ZERO,
                    cleanup_settle_delay: Duration::ZERO,
                },
                &RealFileOps,
                &RealExtractor,
                &DummyLauncher,
            )
            .expect_err("missing staged zip must fail cleanly");
        assert!(matches!(err, SelfUpdateError::StagedArchiveMissing(_)));
        assert!(!ws.install_in_progress);
        assert!(ws.can_install_update_now());
        assert!(matches!(
            ws.updater.phase,
            UpdatePhase::Error {
                kind: UpdateErrorKind::DownloadOrInstall,
                retryable: true,
                ..
            }
        ));

        // Verify job starter works again once latch cleared (local sim validation runs instead of early-returning).
        ws.try_start_local_sim(&ctx);
        assert!(
            ws.sim_ui.local_error.is_some(),
            "try_start_local_sim must run again after latch is cleared on failure"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn wp_f8_weekly_plan_completed_isolated_from_run_selection_and_honors_install_latch() {
        use engine::weekly_plan::{
            WEEKLY_PLAN_RESULT_VERSION, WeeklyPlanSimKind, WeeklyPlanSimResult,
        };
        use std::sync::mpsc::channel;

        let ctx = egui::Context::default();
        let (tx_sim, rx_sim) = channel::<SimMsg>();
        let mut ws = WorkspaceState::default();
        ws.gear_sel
            .insert("rogue/subtlety_nem".into(), "existing_run".into());
        ws.sim_job.set(SimJobHandle::from_rx_for_test(rx_sim));
        ws.weekly_plan_running_kind = Some(WeeklyPlanSimKind::Vault);

        // Active sim_job blocks starting another Weekly Plan sim or update install.
        assert!(!ws.can_install_update_now());
        ws.try_start_weekly_plan_sim(WeeklyPlanSimKind::Crests, &ctx);
        assert!(ws.weekly_plan_error.is_none());

        let result = WeeklyPlanSimResult {
            version: WEEKLY_PLAN_RESULT_VERSION,
            kind: WeeklyPlanSimKind::Vault,
            char_key: "rogue/subtlety_nem".into(),
            generated_at_ymd: "2026-12-26".into(),
            focus: "m+".into(),
            input_fingerprint: "v1:deadbeef00000002".into(),
            simc_version: Some("1210-01".into()),
            loot_spec: Some("subtlety".into()),
            skipped_choices: Vec::new(),
            entries: Vec::new(),
        };
        tx_sim
            .send(SimMsg::WeeklyPlanCompleted {
                kind: WeeklyPlanSimKind::Vault,
                char_key: "rogue/subtlety_nem".into(),
                result: result.clone(),
            })
            .unwrap();
        ws.poll();

        assert!(!ws.sim_job.is_active());
        assert!(ws.weekly_plan_running_kind.is_none());
        assert!(
            ws.pending_select.is_none(),
            "WeeklyPlanCompleted must NEVER alter pending_select or normal run selection"
        );
        assert_eq!(
            ws.gear_sel.get("rogue/subtlety_nem").map(String::as_str),
            Some("existing_run")
        );
        assert_eq!(
            ws.weekly_plan_results
                .get(&("rogue/subtlety_nem".into(), WeeklyPlanSimKind::Vault)),
            Some(&result)
        );

        // install_in_progress blocks both try_start_weekly_plan_sim and try_start_droptimizer_from_weekly_plan.
        ws.install_in_progress = true;
        ws.try_start_weekly_plan_sim(WeeklyPlanSimKind::Vault, &ctx);
        ws.try_start_droptimizer_from_weekly_plan(&ctx);
        assert!(!ws.sim_job.is_active());
        assert!(ws.weekly_plan_error.is_none());
    }

    #[test]
    fn f6_cancel_local_sim_clears_weekly_plan_running_kind_so_next_sim_error_routes_to_local_error()
    {
        use engine::weekly_plan::WeeklyPlanSimKind;
        use std::sync::mpsc::channel;

        let (_tx_wp, rx_wp) = channel::<SimMsg>();
        let mut ws = WorkspaceState::default();
        ws.sim_job.set(SimJobHandle::from_rx_for_test(rx_wp));
        ws.weekly_plan_running_kind = Some(WeeklyPlanSimKind::Vault);

        // Cancel the Weekly Plan sim -> weekly_plan_running_kind MUST be cleared immediately.
        ws.cancel_local_sim();
        assert!(ws.weekly_plan_running_kind.is_none());

        // Subsequent Sim & Import failure MUST route to sim_ui.local_error, NOT weekly_plan_error.
        let (tx_sim, rx_sim) = channel::<SimMsg>();
        ws.sim_job.set(SimJobHandle::from_rx_for_test(rx_sim));
        tx_sim
            .send(SimMsg::Failed {
                message: "Sim & Import error".into(),
                details: "exit code 1".into(),
            })
            .unwrap();
        ws.poll();

        assert!(ws.weekly_plan_error.is_none());
        assert_eq!(
            ws.sim_ui.local_error.as_ref().map(|e| e.message.as_str()),
            Some("Sim & Import error")
        );
    }
}
