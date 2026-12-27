//! Background loader: finds characters and runs, builds reports, and re-reads a run when its
//! files change. The window never touches the disk itself.
use crate::engine_mgr;
use engine::items::ItemDb;
use engine::raidbots_catalog::RaidbotsCatalog;
use engine::rank::{self, Context, Focus, Inputs, Report, RunKind};
use engine::runs::{self, Run};
use engine::simc_json::{Stage, Tag, read_stage};
use engine::weekly_plan::{
    DroptimizerRunInfo, UpgradeCatalog, WEEKLY_PLAN_RESULT_VERSION, WeeklyPlanSimKind,
    WeeklyPlanSimResult, derive_droptimizer_run_info,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime};

/// Canonical persistent application data directory name across platforms.
pub const APP_DATA_DIR_NAME: &str = "NemSimCoach";

#[derive(Clone)]
pub struct RunData {
    pub run: Run,
    pub report: Report,
    /// Precomputed off-UI-thread Droptimizer metadata (`F1`: avoids per-frame disk I/O in UI).
    pub droptimizer_info: Option<DroptimizerRunInfo>,
}

impl RunData {
    pub fn sets(&self) -> usize {
        self.report.rows.len()
    }
    pub fn has_drops(&self) -> bool {
        self.report.rows.iter().any(|r| {
            matches!(r.origin, rank::Origin::Drop | rank::Origin::Catalyst) && r.items.len() == 1
        })
    }
}

#[derive(Clone)]
pub struct CharData {
    pub key: String,
    pub dir: PathBuf,
    pub runs: Vec<Arc<RunData>>,
}

impl CharData {
    pub fn name(&self) -> String {
        self.runs
            .iter()
            .map(|r| r.report.player.clone())
            .find(|p| !p.is_empty())
            .unwrap_or_else(|| self.key.rsplit('/').next().unwrap_or(&self.key).to_string())
    }
    pub fn spec(&self) -> String {
        self.runs
            .iter()
            .map(|r| r.report.spec.clone())
            .find(|p| !p.is_empty())
            .unwrap_or_default()
    }
    /// The run the overview opens on: a run with a meta file first, then one with drops,
    /// then the newest gear run, falling back to the newest run of any kind.
    pub fn default_gear(&self) -> Option<&Arc<RunData>> {
        self.runs
            .iter()
            .filter(|r| r.report.kind == RunKind::Gear)
            .max_by_key(|r| (r.run.meta.is_some(), r.has_drops(), r.run.modified))
            .or_else(|| self.runs.iter().max_by_key(|r| r.run.modified))
    }
    pub fn latest_talents(&self) -> Option<&Arc<RunData>> {
        self.runs
            .iter()
            .filter(|r| r.report.kind == RunKind::Talents)
            .max_by_key(|r| r.run.modified)
    }
    pub fn find(&self, id: &str) -> Option<&Arc<RunData>> {
        self.runs.iter().find(|r| r.run.id == id)
    }
}

pub struct Snapshot {
    pub chars: Vec<CharData>,
    pub raidbots: bool,
    pub has_bonuses: bool,
    pub upgrade_catalog: Option<Arc<UpgradeCatalog>>,
    pub weekly_plan_results: BTreeMap<(String, WeeklyPlanSimKind), WeeklyPlanSimResult>,
}

pub enum Msg {
    Snapshot(Snapshot),
    Status(String),
}

type RbDirStamp = (Option<FileStamp>, FileStamp);

#[derive(Default)]
struct SharedCatalogState {
    loading: bool,
    stamp: Option<RbDirStamp>,
    catalog: Option<Arc<RaidbotsCatalog>>,
}

/// RAII guard ensuring `SharedCatalogState::loading` is always cleared and waiters notified,
/// even if catalog parsing unwinds via panic.
struct LoadingGuard<'a> {
    shared: &'a (Mutex<SharedCatalogState>, Condvar),
    active: bool,
}

impl<'a> LoadingGuard<'a> {
    fn new(shared: &'a (Mutex<SharedCatalogState>, Condvar)) -> Self {
        Self {
            shared,
            active: true,
        }
    }

    fn finish_with(mut self, stamp: Option<RbDirStamp>, catalog: Option<Arc<RaidbotsCatalog>>) {
        let (lock, cvar) = self.shared;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.loading = false;
        if let Some(st) = stamp {
            g.stamp = Some(st);
        }
        if let Some(cat) = catalog {
            g.catalog = Some(cat);
        }
        cvar.notify_all();
        self.active = false;
    }
}

impl Drop for LoadingGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let (lock, cvar) = self.shared;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            g.loading = false;
            cvar.notify_all();
        }
    }
}

fn rb_dir_stamp(rb_dir: &Path) -> Option<RbDirStamp> {
    let equip = optional_file_stamp(&rb_dir.join("rb_equippable-items.json"))?;
    let inst = optional_file_stamp(&rb_dir.join("rb_instances.json"));
    Some((inst, equip))
}

/// Immediate reload wake handle so completed sims, Raidbots imports, and newly downloaded
/// Raidbots item data refresh without polling lag, plus synchronized ownership of the single
/// parsed `Arc<RaidbotsCatalog>` shared across the model loader, local sim runner, and importers.
#[derive(Clone)]
pub struct ReloadHandle {
    state: Arc<(Mutex<(bool, bool)>, Condvar)>,
    shared_catalog: Arc<(Mutex<SharedCatalogState>, Condvar)>,
}

impl ReloadHandle {
    pub fn trigger(&self, reload_raidbots: bool) {
        let (lock, cvar) = &*self.state;
        if let Ok(mut g) = lock.lock() {
            g.0 = true;
            if reload_raidbots {
                g.1 = true;
            }
            cvar.notify_all();
        }
    }

    /// Returns a cheap `Arc` clone of the shared `RaidbotsCatalog`, if already loaded.
    pub fn raidbots_catalog(&self) -> Option<Arc<RaidbotsCatalog>> {
        let (lock, _) = &*self.shared_catalog;
        lock.lock()
            .ok()
            .and_then(|g| g.catalog.as_ref().map(Arc::clone))
    }

    /// Load-or-wait helper intended for background worker threads (e.g. `sim_runner`).
    ///
    /// - Returns `Ok(None)` immediately when Raidbots files are absent from disk.
    /// - If the model loader (or another worker) is currently parsing the 53 MB catalog, waits on
    ///   the condvar (checking `is_cancelled` every 50 ms) instead of double-parsing or skipping
    ///   Top Gear unique-equipped / embellishment limits.
    /// - Detects on-disk `(mtime, len)` changes on both Raidbots JSONs and reloads once when stale.
    pub fn wait_or_load_catalog<F>(
        &self,
        root: &Path,
        is_cancelled: F,
    ) -> Result<Option<Arc<RaidbotsCatalog>>, String>
    where
        F: Fn() -> bool,
    {
        let rb_dir = root.join("shared").join("raidbots");
        let Some(disk_stamp) = rb_dir_stamp(&rb_dir) else {
            return Ok(None);
        };
        let (lock, cvar) = &*self.shared_catalog;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if is_cancelled() {
                return Err("cancelled".into());
            }
            if guard.loading {
                let res = cvar.wait_timeout(guard, Duration::from_millis(50));
                guard = match res {
                    Ok((g, _)) => g,
                    Err(poisoned) => poisoned.into_inner().0,
                };
                continue;
            }
            if guard.stamp == Some(disk_stamp)
                && let Some(ref cat) = guard.catalog
            {
                return Ok(Some(Arc::clone(cat)));
            }
            // Claim loading slot so concurrent callers wait instead of double-parsing.
            guard.loading = true;
            drop(guard);
            let load_guard = LoadingGuard::new(self.shared_catalog.as_ref());

            match RaidbotsCatalog::from_dir_resilient(&rb_dir).map(Arc::new) {
                Ok(cat) => {
                    load_guard.finish_with(Some(disk_stamp), Some(Arc::clone(&cat)));
                    return Ok(Some(cat));
                }
                Err(e) => {
                    load_guard.finish_with(None, None);
                    return Err(e);
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn new_for_test() -> Self {
        Self {
            state: Arc::new((Mutex::new((false, false)), Condvar::new())),
            shared_catalog: Arc::new((Mutex::new(SharedCatalogState::default()), Condvar::new())),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_loading_for_test(
        &self,
        loading: bool,
        stamp: Option<RbDirStamp>,
        catalog: Option<Arc<RaidbotsCatalog>>,
    ) {
        let (lock, cvar) = &*self.shared_catalog;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.loading = loading;
        if stamp.is_some() {
            g.stamp = stamp;
        }
        if catalog.is_some() {
            g.catalog = catalog;
        }
        cvar.notify_all();
    }
}

/// Starts the loader thread with explicit `app_data` for off-UI-thread `UpgradeCatalog`,
/// `has_bonuses`, and saved Weekly Plan result reloading (`WP-F3`, `WP-F8`).
pub fn start_with_app_data(
    root: PathBuf,
    app_data: PathBuf,
    ctx: eframe::egui::Context,
) -> (Receiver<Msg>, ReloadHandle) {
    let (tx, rx) = channel();
    let state = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let shared_catalog = Arc::new((Mutex::new(SharedCatalogState::default()), Condvar::new()));
    let handle = ReloadHandle {
        state: state.clone(),
        shared_catalog: shared_catalog.clone(),
    };
    std::thread::spawn(move || run_loop(root, app_data, tx, ctx, state, shared_catalog));
    (rx, handle)
}

type FileStamp = (SystemTime, u64);

fn file_stamp(p: &Path) -> FileStamp {
    std::fs::metadata(p)
        .map(|m| (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len()))
        .unwrap_or((SystemTime::UNIX_EPOCH, 0))
}

fn optional_file_stamp(p: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(p).ok()?;
    meta.is_file().then(|| {
        (
            meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            meta.len(),
        )
    })
}

fn stages_stamp(run: &Run) -> Vec<(Tag, FileStamp)> {
    run.stages
        .iter()
        .map(|(tag, p)| (*tag, file_stamp(p)))
        .collect()
}

fn inputs_dir_stamp(dir: &Path) -> Vec<(String, FileStamp)> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) == Some("simc") {
                out.push((e.file_name().to_string_lossy().into_owned(), file_stamp(&p)));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ReportStamp {
    stages: Vec<(Tag, FileStamp)>,
    meta: Option<FileStamp>,
    inputs: Vec<(String, FileStamp)>,
    candidates: Option<FileStamp>,
}

type StagesCacheEntry = (Vec<(Tag, FileStamp)>, BTreeMap<Tag, Stage>, Vec<String>);

#[derive(Default)]
struct LoaderState {
    // <class>/<char> -> (candidates.json stamp, merged ItemDb)
    db_by_char: HashMap<String, (Option<FileStamp>, ItemDb)>,
    // Characters whose last `candidates.json` parse failed (never cached as empty; retried next poll).
    failed_candidates: HashSet<String>,
    // Input directories whose last `.simc` load had an I/O read error (retried next poll).
    failed_inputs_dirs: HashSet<PathBuf>,
    raidbots: Option<Arc<ItemDb>>,
    raidbots_full: bool,
    bonuses_stamp: Option<FileStamp>,
    has_bonuses: bool,
    upgrade_catalog: Option<Arc<UpgradeCatalog>>,
    weekly_plan_stamps: BTreeMap<(String, WeeklyPlanSimKind), FileStamp>,
    weekly_plan_results: BTreeMap<(String, WeeklyPlanSimKind), WeeklyPlanSimResult>,
    // (<class>/<char>, run_id) -> (full stamp, shared Arc<RunData>)
    cache: HashMap<(String, String), (ReportStamp, Arc<RunData>)>,
    // (<class>/<char>, run_id) -> (stages-only stamp, parsed stages, stage errors)
    stages_cache: HashMap<(String, String), StagesCacheEntry>,
    inputs_cache: HashMap<PathBuf, (Vec<(String, FileStamp)>, Inputs)>,
    last_keys: BTreeMap<(String, String), ReportStamp>,
    has_emitted: bool,
    #[cfg(test)]
    stage_parse_count: usize,
    #[cfg(test)]
    report_build_count: usize,
}

impl LoaderState {
    fn apply_raidbots_db(&mut self, rb: Arc<ItemDb>, full_ready: bool) {
        self.db_by_char.clear();
        self.raidbots = Some(rb);
        self.raidbots_full = full_ready;
        self.cache.clear();
    }

    fn refresh_bonuses(&mut self, root: &Path) -> bool {
        let present = engine_mgr::probe_raidbots_bonuses(root);
        let bonuses_path = root.join("shared").join("raidbots").join("rb_bonuses.json");
        let stamp = present
            .then(|| optional_file_stamp(&bonuses_path))
            .flatten();
        if stamp == self.bonuses_stamp && present == self.has_bonuses {
            return false;
        }
        self.bonuses_stamp = stamp;
        self.has_bonuses = present;
        self.upgrade_catalog = if present {
            UpgradeCatalog::load_from_path(&bonuses_path)
                .ok()
                .map(Arc::new)
        } else {
            None
        };
        true
    }

    fn refresh_weekly_plan_results(&mut self, app_data: &Path) -> bool {
        let wp_dir = app_data.join("WeeklyPlan");
        let mut found: BTreeMap<(String, WeeklyPlanSimKind), (PathBuf, FileStamp)> =
            BTreeMap::new();
        if let Ok(classes) = std::fs::read_dir(&wp_dir) {
            for cls in classes.flatten() {
                let cls_path = cls.path();
                if !cls_path.is_dir() {
                    continue;
                }
                let cls_name = cls.file_name().to_string_lossy().into_owned();
                let Ok(chars) = std::fs::read_dir(&cls_path) else {
                    continue;
                };
                for ch in chars.flatten() {
                    let ch_path = ch.path();
                    if !ch_path.is_dir() {
                        continue;
                    }
                    let ch_name = ch.file_name().to_string_lossy().into_owned();
                    let char_key = format!("{cls_name}/{ch_name}");
                    for kind in [WeeklyPlanSimKind::Vault, WeeklyPlanSimKind::Crests] {
                        let res_path = ch_path.join(kind.folder_name()).join("result.json");
                        if let Some(st) = optional_file_stamp(&res_path) {
                            found.insert((char_key.clone(), kind), (res_path, st));
                        }
                    }
                }
            }
        }

        let new_stamps: BTreeMap<(String, WeeklyPlanSimKind), FileStamp> =
            found.iter().map(|(k, (_, st))| (k.clone(), *st)).collect();
        if new_stamps == self.weekly_plan_stamps {
            return false;
        }

        self.weekly_plan_results
            .retain(|k, _| new_stamps.contains_key(k));
        for (key, (path, st)) in found {
            let fresh = self.weekly_plan_stamps.get(&key) == Some(&st)
                && self.weekly_plan_results.contains_key(&key);
            if fresh {
                continue;
            }
            if let Ok(bytes) = std::fs::read(&path)
                && let Ok(parsed) = serde_json::from_slice::<WeeklyPlanSimResult>(&bytes)
                && parsed.version == WEEKLY_PLAN_RESULT_VERSION
            {
                self.weekly_plan_results.insert(key, parsed);
            } else {
                self.weekly_plan_results.remove(&key);
            }
        }
        self.weekly_plan_stamps = new_stamps;
        true
    }

    #[cfg(test)]
    fn poll_once(&mut self, root: &Path, force_emit: bool) -> Option<Snapshot> {
        self.poll_once_with_app_data(root, root, force_emit)
    }

    fn poll_once_with_app_data(
        &mut self,
        root: &Path,
        app_data: &Path,
        force_emit: bool,
    ) -> Option<Snapshot> {
        let bonuses_changed = self.refresh_bonuses(root);
        let wp_changed = self.refresh_weekly_plan_results(app_data);
        let chars = runs::discover(root);

        // Compute per-directory `.simc` stamps and per-character `candidates.json` stamps once per poll.
        let mut dir_stamps: HashMap<PathBuf, Vec<(String, FileStamp)>> = HashMap::new();
        let mut cand_stamps: HashMap<String, Option<FileStamp>> = HashMap::new();
        let mut current_keys: BTreeMap<(String, String), ReportStamp> = BTreeMap::new();
        for ch in &chars {
            let cand_st = optional_file_stamp(&ch.sims_dir().join("candidates.json"));
            cand_stamps.insert(ch.key.clone(), cand_st);
            for run in &ch.runs {
                let in_st = dir_stamps
                    .entry(run.dir.clone())
                    .or_insert_with(|| inputs_dir_stamp(&run.dir))
                    .clone();
                let rep_st = ReportStamp {
                    stages: stages_stamp(run),
                    meta: run.meta.as_deref().map(file_stamp),
                    inputs: in_st,
                    candidates: cand_st,
                };
                current_keys.insert((ch.key.clone(), run.id.clone()), rep_st);
            }
        }

        // Retry any previously failed candidates.json or .simc reads even if mtime+size matched.
        let mut retry_recovered = false;
        let mut prefetched_cands: HashMap<String, ItemDb> = HashMap::new();
        if !self.failed_candidates.is_empty() {
            for ch in &chars {
                if !self.failed_candidates.contains(&ch.key) {
                    continue;
                }
                let cand_path = ch.sims_dir().join("candidates.json");
                if !cand_path.is_file() {
                    retry_recovered = true;
                } else if let Ok(db) = ItemDb::from_candidates(&cand_path) {
                    prefetched_cands.insert(ch.key.clone(), db);
                    retry_recovered = true;
                }
            }
        }
        let mut prefetched_inputs: HashMap<PathBuf, Inputs> = HashMap::new();
        if !self.failed_inputs_dirs.is_empty() {
            for dir in dir_stamps.keys() {
                if !self.failed_inputs_dirs.contains(dir) {
                    continue;
                }
                let (inputs, had_err) = Inputs::load_checked(dir);
                if !had_err {
                    prefetched_inputs.insert(dir.clone(), inputs);
                    retry_recovered = true;
                }
            }
        }

        let changed = !self.has_emitted
            || force_emit
            || bonuses_changed
            || wp_changed
            || retry_recovered
            || current_keys != self.last_keys;
        if !changed {
            return None;
        }

        // Prune stale cache entries for deleted runs, characters, or directories.
        self.cache.retain(|k, _| current_keys.contains_key(k));
        self.stages_cache
            .retain(|k, _| current_keys.contains_key(k));
        let active_chars: HashSet<&str> = chars.iter().map(|c| c.key.as_str()).collect();
        self.db_by_char
            .retain(|k, _| active_chars.contains(k.as_str()));
        self.failed_candidates
            .retain(|k| active_chars.contains(k.as_str()));
        let active_dirs: HashSet<&Path> = chars
            .iter()
            .flat_map(|c| c.runs.iter().map(|r| r.dir.as_path()))
            .collect();
        self.inputs_cache
            .retain(|p, _| active_dirs.contains(p.as_path()));
        self.failed_inputs_dirs
            .retain(|p| active_dirs.contains(p.as_path()));

        let mut out = Vec::with_capacity(chars.len());
        for ch in &chars {
            let cand_st = cand_stamps.get(&ch.key).copied().flatten();
            let db_cached_ok = self
                .db_by_char
                .get(&ch.key)
                .is_some_and(|(st, _)| *st == cand_st)
                && !self.failed_candidates.contains(&ch.key);

            let mut fallback_db: Option<ItemDb> = None;
            let mut char_cand_failed = false;
            if !db_cached_ok {
                match cand_st {
                    None => {
                        let mut db = ItemDb::default();
                        if let Some(rb) = &self.raidbots {
                            db.merge((**rb).clone());
                        }
                        self.failed_candidates.remove(&ch.key);
                        self.db_by_char.insert(ch.key.clone(), (None, db));
                    }
                    Some(_) => {
                        let res = if let Some(prefetched) = prefetched_cands.remove(&ch.key) {
                            Ok(prefetched)
                        } else {
                            ItemDb::from_candidates(&ch.sims_dir().join("candidates.json"))
                        };
                        match res {
                            Ok(mut db) => {
                                if let Some(rb) = &self.raidbots {
                                    db.merge((**rb).clone());
                                }
                                self.failed_candidates.remove(&ch.key);
                                self.db_by_char.insert(ch.key.clone(), (cand_st, db));
                            }
                            Err(_) => {
                                // Never cache a candidates.json parse error as empty!
                                char_cand_failed = true;
                                self.db_by_char.remove(&ch.key);
                                self.failed_candidates.insert(ch.key.clone());
                                let mut tmp = ItemDb::default();
                                if let Some(rb) = &self.raidbots {
                                    tmp.merge((**rb).clone());
                                }
                                fallback_db = Some(tmp);
                            }
                        }
                    }
                }
            }
            let db: &ItemDb = match &fallback_db {
                Some(tmp) => tmp,
                None => &self.db_by_char[&ch.key].1,
            };

            let mut runs_out = Vec::with_capacity(ch.runs.len());
            for run in &ch.runs {
                let key = (ch.key.clone(), run.id.clone());
                let rep_st = current_keys[&key].clone();
                let fresh = !char_cand_failed
                    && !self.failed_inputs_dirs.contains(&run.dir)
                    && self.cache.get(&key).is_some_and(|(s, _)| *s == rep_st);
                if fresh {
                    runs_out.push(Arc::clone(&self.cache[&key].1));
                    continue;
                }

                let dir_st = &rep_st.inputs;
                let inputs_ok = !self.failed_inputs_dirs.contains(&run.dir)
                    && self
                        .inputs_cache
                        .get(&run.dir)
                        .is_some_and(|(m, _)| m == dir_st);
                let mut temp_inputs: Option<Inputs> = None;
                let mut dir_had_err = false;
                if !inputs_ok {
                    let (loaded, had_err) =
                        if let Some(prefetched) = prefetched_inputs.remove(&run.dir) {
                            (prefetched, false)
                        } else {
                            Inputs::load_checked(&run.dir)
                        };
                    if had_err {
                        dir_had_err = true;
                        self.inputs_cache.remove(&run.dir);
                        self.failed_inputs_dirs.insert(run.dir.clone());
                        temp_inputs = Some(loaded);
                    } else {
                        self.failed_inputs_dirs.remove(&run.dir);
                        self.inputs_cache
                            .insert(run.dir.clone(), (dir_st.clone(), loaded));
                    }
                }
                let inputs: &Inputs = match &temp_inputs {
                    Some(tmp) => tmp,
                    None => &self.inputs_cache[&run.dir].1,
                };

                let stages_fresh = self
                    .stages_cache
                    .get(&key)
                    .is_some_and(|(s, _, _)| *s == rep_st.stages);
                if !stages_fresh {
                    #[cfg(test)]
                    {
                        self.stage_parse_count += 1;
                    }
                    let mut stages = BTreeMap::new();
                    let mut stage_errors = Vec::new();
                    for (tag, path) in &run.stages {
                        match read_stage(path) {
                            Ok(s) => {
                                stages.insert(*tag, s);
                            }
                            Err(e) => stage_errors.push(format!("{}: {e}", tag.long())),
                        }
                    }
                    self.stages_cache
                        .insert(key.clone(), (rep_st.stages.clone(), stages, stage_errors));
                }
                let (_, cached_stages, cached_errors) = &self.stages_cache[&key];
                #[cfg(test)]
                {
                    self.report_build_count += 1;
                }
                let report = rank::build_from_stages(
                    run,
                    cached_stages,
                    cached_errors,
                    &Context { db, inputs },
                    Focus::MPlus,
                );
                let droptimizer_info = derive_droptimizer_run_info(run, &report);
                let run_arc = Arc::new(RunData {
                    run: run.clone(),
                    report,
                    droptimizer_info,
                });
                if !char_cand_failed && !dir_had_err {
                    self.cache
                        .insert(key.clone(), (rep_st, Arc::clone(&run_arc)));
                } else {
                    self.cache.remove(&key);
                }
                runs_out.push(run_arc);
            }
            out.push(CharData {
                key: ch.key.clone(),
                dir: ch.dir.clone(),
                runs: runs_out,
            });
        }
        self.last_keys = current_keys;
        self.has_emitted = true;
        Some(Snapshot {
            chars: out,
            raidbots: self.raidbots_full,
            has_bonuses: self.has_bonuses,
            upgrade_catalog: self.upgrade_catalog.clone(),
            weekly_plan_results: self.weekly_plan_results.clone(),
        })
    }
}

fn load_raidbots_into(
    loader: &mut LoaderState,
    root: &Path,
    tx: &Sender<Msg>,
    ctx: &eframe::egui::Context,
    shared_catalog: &Arc<(Mutex<SharedCatalogState>, Condvar)>,
) -> Option<RbDirStamp> {
    load_raidbots_into_with(
        loader,
        root,
        tx,
        ctx,
        shared_catalog,
        RaidbotsCatalog::from_dir_resilient,
    )
}

fn load_raidbots_into_with<F>(
    loader: &mut LoaderState,
    root: &Path,
    tx: &Sender<Msg>,
    ctx: &eframe::egui::Context,
    shared_catalog: &Arc<(Mutex<SharedCatalogState>, Condvar)>,
    parse_catalog: F,
) -> Option<RbDirStamp>
where
    F: FnOnce(&Path) -> Result<RaidbotsCatalog, String>,
{
    let dir = root.join("shared").join("raidbots");
    let disk_stamp = rb_dir_stamp(&dir)?;
    let (lock, cvar) = &**shared_catalog;

    // If another worker (e.g. sim thread) already parsed this exact file stamp, reuse its Arc!
    {
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        while g.loading {
            g = match cvar.wait(g) {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
        if g.stamp == Some(disk_stamp)
            && let Some(ref cat) = g.catalog
        {
            loader.apply_raidbots_db(Arc::new(cat.item_db().clone()), cat.has_instances());
            return Some(disk_stamp);
        }
        g.loading = true;
    }
    let load_guard = LoadingGuard::new(shared_catalog.as_ref());

    let _ = tx.send(Msg::Status("Reading Raidbots item data…".into()));
    ctx.request_repaint();
    let res = parse_catalog(&dir).map(Arc::new);

    match res {
        Ok(cat_arc) => {
            let full_ready = cat_arc.has_instances();
            let inst_err = cat_arc.instances_error().map(str::to_owned);
            load_guard.finish_with(Some(disk_stamp), Some(Arc::clone(&cat_arc)));
            loader.apply_raidbots_db(Arc::new(cat_arc.item_db().clone()), full_ready);
            if let Some(err) = inst_err {
                let _ = tx.send(Msg::Status(format!(
                    "Raidbots instance data unavailable ({err}); Top Gear item rules active"
                )));
            } else {
                let _ = tx.send(Msg::Status(String::new()));
            }
            Some(disk_stamp)
        }
        Err(e) => {
            load_guard.finish_with(None, None);
            let _ = tx.send(Msg::Status(format!(
                "Raidbots data not read ({e}); item names come from candidates.json"
            )));
            ctx.request_repaint();
            None
        }
    }
}

fn run_loop(
    root: PathBuf,
    app_data: PathBuf,
    tx: Sender<Msg>,
    ctx: eframe::egui::Context,
    wake: Arc<(Mutex<(bool, bool)>, Condvar)>,
    shared_catalog: Arc<(Mutex<SharedCatalogState>, Condvar)>,
) {
    // Sweep orphaned `.run-stage-<dead-pid>-*` directories from previous crashes off the UI thread.
    let _ = crate::atomic_fs::sweep_stale_staging_dirs(&root);

    let mut loader = LoaderState::default();
    let mut loaded_rb_stamp: Option<RbDirStamp> = None;
    let mut failed_rb_stamp: Option<RbDirStamp> = None;
    let mut force_emit = false;
    let rb_dir = root.join("shared").join("raidbots");

    loop {
        // After the initial fast startup snapshot, detect new or modified Raidbots JSON files
        // by `(mtime, len)` BEFORE polling so reports rebuild once with warm caches.
        let disk_rb_stamp = rb_dir_stamp(&rb_dir);
        let should_load_rb = loader.has_emitted
            && disk_rb_stamp.is_some()
            && disk_rb_stamp != loaded_rb_stamp
            && disk_rb_stamp != failed_rb_stamp;
        if should_load_rb {
            if let Some(st) = load_raidbots_into(&mut loader, &root, &tx, &ctx, &shared_catalog) {
                loaded_rb_stamp = Some(st);
                failed_rb_stamp = None;
                force_emit = true;
            } else {
                failed_rb_stamp = disk_rb_stamp;
            }
        }
        if let Some(snap) = loader.poll_once_with_app_data(&root, &app_data, force_emit) {
            let _ = tx.send(Msg::Snapshot(snap));
            ctx.request_repaint();
        }
        force_emit = false;
        let disk_rb_stamp_post = rb_dir_stamp(&rb_dir);
        if disk_rb_stamp_post.is_some()
            && disk_rb_stamp_post != loaded_rb_stamp
            && disk_rb_stamp_post != failed_rb_stamp
        {
            if let Some(st) = load_raidbots_into(&mut loader, &root, &tx, &ctx, &shared_catalog) {
                loaded_rb_stamp = Some(st);
                failed_rb_stamp = None;
                force_emit = true;
                continue;
            } else {
                failed_rb_stamp = disk_rb_stamp_post;
            }
        }
        let (lock, cvar) = &*wake;
        if let Ok(mut g) = lock.lock() {
            if !g.0 {
                let res = cvar.wait_timeout(g, Duration::from_secs(2));
                if let Ok((guard, _)) = res {
                    g = guard;
                } else {
                    continue;
                }
            }
            let woke = g.0;
            let reload_rb = g.1;
            g.0 = false;
            g.1 = false;
            if woke {
                // Keep `stages_cache` and `inputs_cache` warm — file stamps detect actual changes.
                force_emit = true;
            }
            if reload_rb {
                loaded_rb_stamp = None;
                failed_rb_stamp = None;
            }
        }
    }
}

/// Resolves the macOS persistent app data directory:
/// `~/Library/Application Support/NemSimCoach`. Never falls back to `/tmp` or a relative CWD.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn macos_app_data_dir_from_home(home: Option<&OsStr>) -> Option<PathBuf> {
    let home = home.filter(|h| !h.is_empty())?;
    Some(
        PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join(APP_DATA_DIR_NAME),
    )
}

/// Resolves the Windows persistent app data directory from standard environment variables.
/// Never falls back to a temp folder or relative CWD.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn windows_app_data_dir(
    local_app_data: Option<&OsStr>,
    app_data: Option<&OsStr>,
    user_profile: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(dir) = local_app_data.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir).join(APP_DATA_DIR_NAME));
    }
    if let Some(dir) = app_data.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir).join(APP_DATA_DIR_NAME));
    }
    let home = user_profile.filter(|v| !v.is_empty())?;
    Some(
        PathBuf::from(home)
            .join("AppData")
            .join("Local")
            .join(APP_DATA_DIR_NAME),
    )
}

/// Resolves the XDG/Unix persistent app data directory.
#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
pub fn unix_app_data_dir(xdg_data_home: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(dir) = xdg_data_home.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir).join(APP_DATA_DIR_NAME));
    }
    let home = home.filter(|v| !v.is_empty())?;
    Some(
        PathBuf::from(home)
            .join(".local")
            .join("share")
            .join(APP_DATA_DIR_NAME),
    )
}

/// Returns the platform-canonical persistent app data directory.
/// - macOS: `~/Library/Application Support/NemSimCoach`
/// - Windows: `%LOCALAPPDATA%\NemSimCoach`
/// - Linux/Unix: `$XDG_DATA_HOME/NemSimCoach` or `~/.local/share/NemSimCoach`
pub fn app_data_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        macos_app_data_dir_from_home(std::env::var_os("HOME").as_deref())
    }
    #[cfg(windows)]
    {
        windows_app_data_dir(
            std::env::var_os("LOCALAPPDATA").as_deref(),
            std::env::var_os("APPDATA").as_deref(),
            std::env::var_os("USERPROFILE").as_deref(),
        )
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        unix_app_data_dir(
            std::env::var_os("XDG_DATA_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
        )
    }
}

/// Standard macOS fallback simming root candidates when launched from a `.app` bundle.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn macos_fallback_roots(home: Option<&OsStr>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(data_dir) = macos_app_data_dir_from_home(home) {
        out.push(data_dir);
    }
    if let Some(home) = home.filter(|h| !h.is_empty()) {
        let h = PathBuf::from(home);
        out.push(h.join("Documents").join("Nem-Sim-Coach"));
        out.push(h.join("Nem-Sim-Coach"));
    }
    out
}

fn find_root_in(
    arg: Option<PathBuf>,
    starts: &[PathBuf],
    fallbacks: &[PathBuf],
) -> Option<PathBuf> {
    if let Some(a) = arg {
        return Some(a);
    }
    for s in starts {
        let mut d: Option<&Path> = Some(s.as_path());
        while let Some(p) = d {
            if p.join("shared").join("raidbots").is_dir() {
                return Some(p.to_path_buf());
            }
            d = p.parent();
        }
    }
    for f in fallbacks {
        if f.join("shared").join("raidbots").is_dir() {
            return Some(f.clone());
        }
    }
    None
}

/// Finds the simming root: explicit `--root`, then upward search for `shared/raidbots`,
/// then platform fallbacks with `shared/raidbots`, and finally defaults to canonical persistent
/// app data (`%LOCALAPPDATA%\NemSimCoach` / `~/Library/Application Support/NemSimCoach`),
/// creating it automatically so `root` is never `None` on first launch.
pub fn find_root(arg: Option<PathBuf>) -> Option<PathBuf> {
    let mut starts = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        starts.push(exe);
    }
    if let Ok(cwd) = std::env::current_dir() {
        starts.push(cwd);
    }
    let mut fallbacks = Vec::new();
    #[cfg(target_os = "macos")]
    {
        fallbacks.extend(macos_fallback_roots(std::env::var_os("HOME").as_deref()));
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Some(data_dir) = app_data_dir() {
            fallbacks.push(data_dir);
        }
    }
    if let Some(found) = find_root_in(arg, &starts, &fallbacks) {
        return Some(found);
    }
    let default_root = app_data_dir()?;
    let _ = std::fs::create_dir_all(&default_root);
    Some(default_root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn macos_data_dir_uses_application_support_and_never_tmp_or_cwd() {
        let home = OsString::from("/Users/testuser");
        let dir = macos_app_data_dir_from_home(Some(home.as_os_str())).unwrap();
        assert_eq!(
            dir,
            PathBuf::from("/Users/testuser")
                .join("Library")
                .join("Application Support")
                .join("NemSimCoach")
        );
        assert_eq!(macos_app_data_dir_from_home(None), None);
        assert_eq!(macos_app_data_dir_from_home(Some(OsStr::new(""))), None);
    }

    #[test]
    fn windows_data_dir_precedence() {
        let local = OsStr::new(r"C:\Users\Test\AppData\Local");
        let roaming = OsStr::new(r"C:\Users\Test\AppData\Roaming");
        let profile = OsStr::new(r"C:\Users\Test");

        assert_eq!(
            windows_app_data_dir(Some(local), Some(roaming), Some(profile)).unwrap(),
            PathBuf::from(local).join("NemSimCoach")
        );
        assert_eq!(
            windows_app_data_dir(None, Some(roaming), Some(profile)).unwrap(),
            PathBuf::from(roaming).join("NemSimCoach")
        );
        assert_eq!(
            windows_app_data_dir(None, None, Some(profile)).unwrap(),
            PathBuf::from(profile)
                .join("AppData")
                .join("Local")
                .join("NemSimCoach")
        );
        assert_eq!(windows_app_data_dir(None, None, None), None);
    }

    #[test]
    fn unix_data_dir_precedence() {
        let xdg = OsStr::new("/home/test/.data");
        let home = OsStr::new("/home/test");
        assert_eq!(
            unix_app_data_dir(Some(xdg), Some(home)).unwrap(),
            PathBuf::from("/home/test/.data").join("NemSimCoach")
        );
        assert_eq!(
            unix_app_data_dir(None, Some(home)).unwrap(),
            PathBuf::from("/home/test")
                .join(".local")
                .join("share")
                .join("NemSimCoach")
        );
        assert_eq!(unix_app_data_dir(None, None), None);
    }

    #[test]
    fn macos_fallback_root_candidates_are_ordered() {
        let home = OsStr::new("/Users/testuser");
        let roots = macos_fallback_roots(Some(home));
        assert_eq!(
            roots,
            vec![
                PathBuf::from("/Users/testuser")
                    .join("Library")
                    .join("Application Support")
                    .join("NemSimCoach"),
                PathBuf::from("/Users/testuser")
                    .join("Documents")
                    .join("Nem-Sim-Coach"),
                PathBuf::from("/Users/testuser").join("Nem-Sim-Coach"),
            ]
        );
        assert!(macos_fallback_roots(None).is_empty());
    }

    #[test]
    fn find_root_checks_explicit_arg_then_ancestors_then_fallbacks() {
        let base =
            std::env::temp_dir().join(format!("nem_sim_coach_root_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let fallback_root = base
            .join("Library")
            .join("Application Support")
            .join("NemSimCoach");
        let raidbots_dir = fallback_root.join("shared").join("raidbots");
        std::fs::create_dir_all(&raidbots_dir).unwrap();

        let explicit = PathBuf::from("/explicit/root");
        assert_eq!(
            find_root_in(
                Some(explicit.clone()),
                &[],
                std::slice::from_ref(&fallback_root)
            ),
            Some(explicit)
        );

        let unrelated = base
            .join("Applications")
            .join("Nem Sim Coach.app")
            .join("Contents")
            .join("MacOS");
        assert_eq!(
            find_root_in(None, &[unrelated], std::slice::from_ref(&fallback_root)),
            Some(fallback_root.clone())
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    fn write_sample_stage(path: &Path, player: &str, spec: &str, dps: f64) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let json = format!(
            r#"{{
                "version": "1210-01",
                "sim": {{
                    "options": {{ "fight_style": "Patchwerk", "desired_targets": 1 }},
                    "players": [{{
                        "name": "{player}",
                        "specialization": "{spec}",
                        "collected_data": {{ "dps": {{ "mean": {dps}, "mean_std_dev": 50.0 }} }}
                    }}],
                    "profilesets": {{ "results": [] }}
                }}
            }}"#
        );
        std::fs::write(path, json).unwrap();
    }

    #[test]
    fn s9_loader_skips_unchanged_emits_on_delete_and_prunes_cache() {
        let root =
            std::env::temp_dir().join(format!("nem_sim_coach_s9_loader_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let out_dir = root
            .join("rogue")
            .join("subtlety_nem")
            .join("sims")
            .join("out");
        let run_a = out_dir.join("runa_1t.json");
        let run_b = out_dir.join("runb_1t.json");
        write_sample_stage(&run_a, "Nem", "Subtlety Rogue", 100_000.0);
        write_sample_stage(&run_b, "Nem", "Subtlety Rogue", 110_000.0);

        let mut loader = LoaderState::default();
        // Initial scan emits snapshot with both runs.
        let snap1 = loader.poll_once(&root, false).expect("initial snapshot");
        assert_eq!(snap1.chars.len(), 1);
        assert_eq!(snap1.chars[0].runs.len(), 2);
        assert_eq!(loader.cache.len(), 2);

        // Unchanged folder emits nothing.
        assert!(loader.poll_once(&root, false).is_none());

        // Deleting a run emits one snapshot and prunes its cache entry.
        std::fs::remove_file(&run_b).unwrap();
        let snap2 = loader
            .poll_once(&root, false)
            .expect("snapshot expected after run deletion");
        assert_eq!(snap2.chars[0].runs.len(), 1);
        assert_eq!(snap2.chars[0].runs[0].run.id, "runa");
        assert_eq!(loader.cache.len(), 1);

        // Subsequent unchanged scan emits nothing again.
        assert!(loader.poll_once(&root, false).is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn s22_loader_separates_same_char_folder_across_classes() {
        let root = std::env::temp_dir().join(format!(
            "nem_sim_coach_s22_class_key_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        write_sample_stage(
            &root
                .join("mage")
                .join("frost_alice")
                .join("sims")
                .join("out")
                .join("scan_1t.json"),
            "Alice",
            "Frost Mage",
            120_000.0,
        );
        write_sample_stage(
            &root
                .join("deathknight")
                .join("frost_alice")
                .join("sims")
                .join("out")
                .join("scan_1t.json"),
            "Alice",
            "Frost Death Knight",
            220_000.0,
        );

        let mut loader = LoaderState::default();
        let snap = loader.poll_once(&root, false).expect("snapshot");
        assert_eq!(snap.chars.len(), 2);
        assert_eq!(loader.cache.len(), 2);
        assert_eq!(loader.db_by_char.len(), 2);

        let dk = snap
            .chars
            .iter()
            .find(|c| c.key == "deathknight/frost_alice")
            .expect("Frost DK entry");
        let mage = snap
            .chars
            .iter()
            .find(|c| c.key == "mage/frost_alice")
            .expect("Frost Mage entry");
        assert_eq!(dk.spec(), "Frost Death Knight");
        assert_eq!(mage.spec(), "Frost Mage");
        assert_eq!(
            dk.runs[0].report.baselines[&engine::simc_json::Tag::T1].mean,
            220_000.0
        );
        assert_eq!(
            mage.runs[0].report.baselines[&engine::simc_json::Tag::T1].mean,
            120_000.0
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn b1_loader_invalidates_cache_on_same_mtime_size_change_and_corrupt_stage_file() {
        let root = std::env::temp_dir().join(format!(
            "nem_sim_coach_b1_loader_stamp_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let stage_path = root
            .join("rogue")
            .join("subtlety_nem")
            .join("sims")
            .join("out")
            .join("scan_1t.json");
        write_sample_stage(&stage_path, "Nem", "Subtlety Rogue", 100_000.0);
        let orig_mtime = std::fs::metadata(&stage_path).unwrap().modified().unwrap();

        let mut loader = LoaderState::default();
        let snap1 = loader.poll_once(&root, false).expect("initial snapshot");
        assert_eq!(
            snap1.chars[0].runs[0].report.baselines[&engine::simc_json::Tag::T1].mean,
            100_000.0
        );

        // Overwrite with different-sized content AND restore the exact same mtime.
        // Without file length in the stamp, LoaderState misses this update.
        write_sample_stage(&stage_path, "Nem", "Subtlety Rogue", 123_456_789.0);
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(&stage_path)
            .unwrap();
        f.set_modified(orig_mtime).unwrap();
        drop(f);

        let snap2 = loader
            .poll_once(&root, false)
            .expect("loader must detect same-mtime file size change");
        assert_eq!(
            snap2.chars[0].runs[0].report.baselines[&engine::simc_json::Tag::T1].mean,
            123_456_789.0
        );

        // Corrupting the stage file must surface stage_errors cleanly without panicking.
        std::fs::write(&stage_path, "{ truncated json").unwrap();
        let snap3 = loader
            .poll_once(&root, true)
            .expect("snapshot after corruption");
        assert!(!snap3.chars[0].runs[0].report.stage_errors.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stages_cache_reuses_parsed_stages_across_raidbots_reload_and_prunes_on_delete() {
        let root =
            std::env::temp_dir().join(format!("nem_sim_coach_stages_cache_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let stage_path = root
            .join("rogue")
            .join("subtlety_nem")
            .join("sims")
            .join("out")
            .join("scan_1t.json");
        write_sample_stage(&stage_path, "Nem", "Subtlety Rogue", 150_000.0);

        let mut loader = LoaderState::default();
        let snap1 = loader.poll_once(&root, false).expect("pass 1");
        assert_eq!(snap1.chars[0].runs.len(), 1);
        assert_eq!(loader.stages_cache.len(), 1);

        // Simulate Raidbots load: clears db_by_char and report cache, keeps stages_cache.
        let mut rb = ItemDb::default();
        rb.insert(
            42,
            engine::items::ItemInfo {
                name: "Test Item".into(),
                kind: engine::items::SourceKind::Dungeon,
                instance: Some("Test Dungeon".into()),
                boss: None,
            },
        );
        loader.apply_raidbots_db(Arc::new(rb), true);

        let snap2 = loader.poll_once(&root, true).expect("pass 2 with raidbots");
        assert!(snap2.raidbots);
        assert_eq!(loader.stages_cache.len(), 1);
        assert_eq!(
            snap2.chars[0].runs[0].report.baselines[&engine::simc_json::Tag::T1].mean,
            150_000.0
        );

        // Deleting the stage file prunes stages_cache too.
        std::fs::remove_file(&stage_path).unwrap();
        let snap3 = loader.poll_once(&root, false).expect("delete snapshot");
        assert!(snap3.chars.is_empty());
        assert!(loader.stages_cache.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn p1_6_candidates_and_simc_edits_invalidate_cache_and_parse_error_never_cached_empty() {
        let root = std::env::temp_dir().join(format!(
            "nem_sim_coach_p1_6_cand_simc_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let sims_dir = root.join("rogue").join("subtlety_nem").join("sims");
        let stage_path = sims_dir.join("out").join("scan_1t.json");
        std::fs::create_dir_all(stage_path.parent().unwrap()).unwrap();
        std::fs::write(
            &stage_path,
            r#"{
                "version": "1210-01",
                "sim": {
                    "options": { "fight_style": "Patchwerk", "desired_targets": 1 },
                    "players": [{
                        "name": "Nem",
                        "specialization": "Subtlety Rogue",
                        "collected_data": { "dps": { "mean": 100000.0, "mean_std_dev": 50.0 } }
                    }],
                    "profilesets": {
                        "results": [
                            { "name": "ring_candidate", "mean": 104000.0, "mean_std_dev": 50.0 }
                        ]
                    }
                }
            }"#,
        )
        .unwrap();
        let simc_path = sims_dir.join("scan.simc");
        let cand_path = sims_dir.join("candidates.json");
        std::fs::write(
            &simc_path,
            "profileset.\"ring_candidate\"+=finger1=,id=158366,ilevel=334\n",
        )
        .unwrap();
        std::fs::write(
            &cand_path,
            r#"[{"id":158366,"name":"Ring V1","source":"M+","boss":"Temple / Galvazzt"}]"#,
        )
        .unwrap();

        let mut loader = LoaderState::default();
        let snap1 = loader.poll_once(&root, false).expect("initial snapshot");
        assert_eq!(snap1.chars[0].runs[0].report.rows[0].title, "Ring V1");

        // 1. Editing candidates.json alone triggers reload without touching the stage JSON.
        std::fs::write(
            &cand_path,
            r#"[{"id":158366,"name":"Ring Version Two","source":"M+","boss":"Temple / Galvazzt"}]"#,
        )
        .unwrap();
        let snap2 = loader
            .poll_once(&root, false)
            .expect("candidates.json edit must trigger snapshot");
        assert_eq!(
            snap2.chars[0].runs[0].report.rows[0].title,
            "Ring Version Two"
        );

        // 2. Editing .simc alone triggers reload without touching the stage JSON.
        std::fs::write(
            &simc_path,
            "profileset.\"ring_candidate\"+=finger1=,id=158367,ilevel=341\n",
        )
        .unwrap();
        let snap3 = loader
            .poll_once(&root, false)
            .expect(".simc edit must trigger snapshot");
        assert_eq!(snap3.chars[0].runs[0].report.rows[0].item_id, Some(158367));

        // 3. Parse error in candidates.json is NEVER cached as empty and recovers automatically.
        std::fs::write(&cand_path, "{ broken json").unwrap();
        let broken_mtime = std::fs::metadata(&cand_path).unwrap().modified().unwrap();
        let _snap4 = loader
            .poll_once(&root, false)
            .expect("corrupt candidates snapshot");
        assert!(loader.failed_candidates.contains("rogue/subtlety_nem"));
        assert!(!loader.db_by_char.contains_key("rogue/subtlety_nem"));
        // Still broken -> no redundant snapshot churn.
        assert!(loader.poll_once(&root, false).is_none());

        // Fix candidates.json (even restoring the exact same mtime!) -> recovers cleanly.
        std::fs::write(
            &cand_path,
            r#"[{"id":158367,"name":"Ring Recovered","source":"M+","boss":"Temple / Boss"}]"#,
        )
        .unwrap();
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(&cand_path)
            .unwrap();
        f.set_modified(broken_mtime).unwrap();
        drop(f);

        let snap5 = loader
            .poll_once(&root, false)
            .expect("fixing candidates.json must recover from parse failure");
        assert_eq!(
            snap5.chars[0].runs[0].report.rows[0].title,
            "Ring Recovered"
        );
        assert!(!loader.failed_candidates.contains("rogue/subtlety_nem"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn p2_1_and_p2_4_raidbots_refresh_preserves_stages_cache_and_reuses_unchanged_run_arcs() {
        let root = std::env::temp_dir().join(format!(
            "nem_sim_coach_p2_1_p2_4_arcs_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let out_dir = root
            .join("rogue")
            .join("subtlety_nem")
            .join("sims")
            .join("out");
        let run_a = out_dir.join("runa_1t.json");
        let run_b = out_dir.join("runb_1t.json");
        write_sample_stage(&run_a, "Nem", "Subtlety Rogue", 100_000.0);
        write_sample_stage(&run_b, "Nem", "Subtlety Rogue", 110_000.0);

        let mut loader = LoaderState::default();
        let snap1 = loader.poll_once(&root, false).expect("snap1");
        assert_eq!(loader.stage_parse_count, 2);
        assert_eq!(loader.report_build_count, 2);
        let run_a_arc1 = Arc::clone(snap1.chars[0].find("runa").unwrap());

        // Modifying only run_b reuses run_a's Arc<RunData> without cloning or rebuilding it.
        write_sample_stage(&run_b, "Nem", "Subtlety Rogue", 125_000.0);
        let snap2 = loader.poll_once(&root, false).expect("snap2");
        let run_a_arc2 = Arc::clone(snap2.chars[0].find("runa").unwrap());
        assert!(
            Arc::ptr_eq(&run_a_arc1, &run_a_arc2),
            "unchanged run must reuse the exact same Arc<RunData>"
        );
        assert_eq!(loader.stage_parse_count, 3);
        assert_eq!(loader.report_build_count, 3);

        // Raidbots refresh rebuilds reports once each while keeping stages_cache warm (0 re-parses).
        loader.apply_raidbots_db(Arc::new(ItemDb::default()), true);
        let snap3 = loader.poll_once(&root, true).expect("snap3");
        assert!(snap3.raidbots);
        assert_eq!(
            loader.stage_parse_count, 3,
            "Raidbots refresh must NOT re-parse cached stages"
        );
        assert_eq!(loader.report_build_count, 5);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn f3c_production_loader_claims_loading_slot_deduplicates_concurrent_waiter_and_recovers_from_panic()
     {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let root = std::env::temp_dir().join(format!(
            "nem_sim_coach_f3c_loader_slot_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let rb_dir = root.join("shared").join("raidbots");
        std::fs::create_dir_all(&rb_dir).unwrap();
        std::fs::write(rb_dir.join("rb_instances.json"), b"[]").unwrap();
        std::fs::write(
            rb_dir.join("rb_equippable-items.json"),
            br#"[{"id":158366,"name":"Loader Test Ring","itemClass":4,"itemSubClass":0,"inventoryType":11}]"#,
        )
        .unwrap();

        let reload = ReloadHandle::new_for_test();
        let shared = reload.shared_catalog.clone();
        let (entered_tx, entered_rx) = channel::<()>();
        let (release_tx, release_rx) = channel::<()>();
        let parse_calls = Arc::new(AtomicUsize::new(0));
        let parse_calls_loader = parse_calls.clone();
        let root_loader = root.clone();
        let shared_loader = shared.clone();

        let loader_thread = std::thread::spawn(move || {
            let mut loader = LoaderState::default();
            let (tx, _rx) = channel::<Msg>();
            let ctx = eframe::egui::Context::default();
            load_raidbots_into_with(
                &mut loader,
                &root_loader,
                &tx,
                &ctx,
                &shared_loader,
                |dir| {
                    parse_calls_loader.fetch_add(1, Ordering::SeqCst);
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv_timeout(Duration::from_secs(5));
                    RaidbotsCatalog::from_dir_resilient(dir)
                },
            )
        });

        // Wait until production loader is actively inside the parse critical section.
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("loader must enter parse callback");
        assert!(
            shared.0.lock().unwrap().loading,
            "production loader must claim shared_catalog.loading = true before parsing"
        );

        // Concurrent caller on ReloadHandle must wait on `loading == true` instead of double-parsing.
        let (waiter_done_tx, waiter_done_rx) = channel::<Arc<RaidbotsCatalog>>();
        let reload_waiter = reload.clone();
        let root_waiter = root.clone();
        let waiter_thread = std::thread::spawn(move || {
            let cat = reload_waiter
                .wait_or_load_catalog(&root_waiter, || false)
                .unwrap()
                .expect("catalog expected");
            let _ = waiter_done_tx.send(cat);
        });

        assert!(
            waiter_done_rx
                .recv_timeout(Duration::from_millis(120))
                .is_err(),
            "concurrent wait_or_load_catalog must block while production loader holds loading=true"
        );

        let _ = release_tx.send(());
        let stamp = loader_thread.join().unwrap();
        assert!(stamp.is_some());
        let waiter_cat = waiter_done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("waiter must wake once loader completes");
        let _ = waiter_thread.join();

        assert!(!shared.0.lock().unwrap().loading);
        assert_eq!(
            parse_calls.load(Ordering::SeqCst),
            1,
            "catalog must be parsed exactly once across loader + concurrent waiter"
        );
        let cached_cat = reload.raidbots_catalog().expect("shared catalog populated");
        assert!(Arc::ptr_eq(&cached_cat, &waiter_cat));

        // Panic during parse must clear `loading` via LoadingGuard Drop so subsequent calls never wedge.
        let reload_panic = ReloadHandle::new_for_test();
        let shared_panic = reload_panic.shared_catalog.clone();
        let root_panic = root.clone();
        let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let mut loader = LoaderState::default();
            let (tx, _rx) = channel::<Msg>();
            let ctx = eframe::egui::Context::default();
            let _ = load_raidbots_into_with(
                &mut loader,
                &root_panic,
                &tx,
                &ctx,
                &shared_panic,
                |_| -> Result<RaidbotsCatalog, String> { panic!("simulated parser panic") },
            );
        }));
        assert!(panic_res.is_err());
        assert!(
            !reload_panic.shared_catalog.0.lock().unwrap().loading,
            "LoadingGuard Drop must clear loading=false after a panic"
        );
        let recovered = reload_panic
            .wait_or_load_catalog(&root, || false)
            .unwrap()
            .expect("subsequent load must succeed without wedging");
        assert!(recovered.item_meta(158366).is_some());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn wp_f3_wp_f8_loader_loads_upgrade_catalog_has_bonuses_and_weekly_plan_results_off_ui_thread()
    {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_wp_model_loader_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("root");
        let app_data = base.join("app_data");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&app_data).unwrap();

        let mut loader = LoaderState::default();
        let snap0 = loader
            .poll_once_with_app_data(&root, &app_data, true)
            .expect("initial snapshot");
        assert!(!snap0.has_bonuses);
        assert!(snap0.upgrade_catalog.is_none());
        assert!(snap0.weekly_plan_results.is_empty());

        // Write synthetic rb_bonuses.json and an isolated saved Vault WeeklyPlanSimResult.
        let rb_dir = root.join("shared").join("raidbots");
        std::fs::create_dir_all(&rb_dir).unwrap();
        std::fs::write(
            rb_dir.join("rb_bonuses.json"),
            r#"{"12841":{"id":12841,"upgrade":{"group":617,"level":1,"max":6,"name":"Hero","fullName":"Hero 1/6","bonusId":12841,"itemLevel":305,"seasonId":37}}}"#,
        )
        .unwrap();

        let saved = WeeklyPlanSimResult {
            version: WEEKLY_PLAN_RESULT_VERSION,
            kind: WeeklyPlanSimKind::Vault,
            char_key: "rogue/subtlety_nemreaper".into(),
            generated_at_ymd: "2026-12-26".into(),
            focus: "m+".into(),
            input_fingerprint: "v1:deadbeef00000001".into(),
            simc_version: Some("1210-01".into()),
            loot_spec: Some("subtlety".into()),
            skipped_choices: Vec::new(),
            entries: Vec::new(),
        };
        crate::sim_runner::publish_weekly_plan_result(&app_data, &saved).unwrap();

        let snap1 = loader
            .poll_once_with_app_data(&root, &app_data, false)
            .expect("bonuses + weekly plan result change must emit fresh snapshot");
        assert!(snap1.has_bonuses);
        assert_eq!(snap1.upgrade_catalog.as_ref().unwrap().season_id(), 37);
        assert_eq!(
            snap1
                .weekly_plan_results
                .get(&("rogue/subtlety_nemreaper".into(), WeeklyPlanSimKind::Vault)),
            Some(&saved)
        );
        // No change on next poll -> None (cached!)
        assert!(
            loader
                .poll_once_with_app_data(&root, &app_data, false)
                .is_none()
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
