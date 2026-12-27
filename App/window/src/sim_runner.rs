//! Asynchronous local SimulationCraft subprocess runner with Windows Job Object teardown,
//! clean cancellation, transactional staging/publish, and wake-callback UI decoupling.
//!
//! Strictly owns subprocess spawning, lifecycle management, Pass 2 merge, and result publishing.
//! Pure profile parsing, protocol generation, and single-pass Raidbots catalog loading live in
//! `engine::simc_profile`, `engine::protocol`, and `engine::raidbots_catalog`.
use crate::atomic_fs::{BatchOp, StagingDir, commit_batch, write_atomic_bytes, ymd};
use crate::engine_mgr::copy;
use crate::model::ReloadHandle;
use engine::protocol::{
    DroptimizerPool, GeneratedMetaEntry, SimType, build_stage_args,
    build_top_gear_combo_pass_with_meta, default_route_simc, generate_crest_sim_input,
    generate_simc_input_with_meta, generate_vault_sim_input, merge_stage_json_profilesets,
    normalize_stages_for_class,
};
use engine::raidbots_catalog::RaidbotsCatalog;
use engine::rank::Focus;
use engine::simc_json::Tag;
use engine::simc_profile::{
    BagItem, ParsedSimc, SpecSimSupport, check_spec_sim_support, safe_slug,
};
use engine::weekly_plan::{
    UpgradeCatalog, WeeklyPlanProfilesetSpec, WeeklyPlanSimKind, WeeklyPlanSimResult,
    build_weekly_plan_sim_result, crest_input_fingerprint, vault_input_fingerprint,
};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Pass2MergeResult {
    Merged,
    Cancelled,
    Failed(String),
}

/// Merges Pass 2 combo stage outputs into Pass 1 `staged_outputs` using sibling files so any
/// failure or cancellation leaves every Pass 1 stage file on disk completely unmodified.
pub(crate) fn merge_pass2_staged_outputs_cancellable<F>(
    staging_dir: &Path,
    run_id: &str,
    staged_outputs: &mut BTreeMap<Tag, PathBuf>,
    combo_outputs: &BTreeMap<Tag, PathBuf>,
    is_cancelled_fn: F,
) -> Pass2MergeResult
where
    F: Fn() -> bool,
{
    if is_cancelled_fn() {
        return Pass2MergeResult::Cancelled;
    }
    if combo_outputs.len() != staged_outputs.len() {
        return Pass2MergeResult::Failed(format!(
            "Pass 2 produced {} of {} expected stage outputs",
            combo_outputs.len(),
            staged_outputs.len()
        ));
    }
    let mut merged_paths: BTreeMap<Tag, PathBuf> = BTreeMap::new();
    for (&tag, combo_path) in combo_outputs {
        if is_cancelled_fn() {
            return Pass2MergeResult::Cancelled;
        }
        let merged_dst = staging_dir.join(format!("{run_id}_merged_{}.json", tag.code()));
        let Some(base_path) = staged_outputs.get(&tag) else {
            return Pass2MergeResult::Failed(format!("missing Pass 1 stage {}", tag.long()));
        };
        let b_txt = match fs::read_to_string(base_path) {
            Ok(t) => t,
            Err(e) => {
                return Pass2MergeResult::Failed(format!("read Pass 1 stage {}: {e}", tag.long()));
            }
        };
        let e_txt = match fs::read_to_string(combo_path) {
            Ok(t) => t,
            Err(e) => {
                return Pass2MergeResult::Failed(format!("read Pass 2 stage {}: {e}", tag.long()));
            }
        };
        let merged = match merge_stage_json_profilesets(&b_txt, &e_txt) {
            Ok(m) => m,
            Err(e) => {
                return Pass2MergeResult::Failed(format!("merge Pass 2 stage {}: {e}", tag.long()));
            }
        };
        if is_cancelled_fn() {
            return Pass2MergeResult::Cancelled;
        }
        if let Err(e) = write_atomic_bytes(&merged_dst, merged.as_bytes()) {
            return Pass2MergeResult::Failed(format!("write merged stage {}: {e}", tag.long()));
        }
        merged_paths.insert(tag, merged_dst);
    }
    if is_cancelled_fn() {
        return Pass2MergeResult::Cancelled;
    }
    *staged_outputs = merged_paths;
    Pass2MergeResult::Merged
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn merge_pass2_staged_outputs(
    staging_dir: &Path,
    run_id: &str,
    staged_outputs: &mut BTreeMap<Tag, PathBuf>,
    combo_outputs: &BTreeMap<Tag, PathBuf>,
) -> bool {
    matches!(
        merge_pass2_staged_outputs_cancellable(
            staging_dir,
            run_id,
            staged_outputs,
            combo_outputs,
            || false
        ),
        Pass2MergeResult::Merged
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimWarning {
    pub summary: String,
    pub log_tail: Vec<String>,
}

#[derive(Clone, Debug)]
pub enum SimMsg {
    Progress {
        stage_idx: usize,
        stage_total: usize,
        stage_label: String,
        elapsed_secs: u64,
        log_tail: Vec<String>,
    },
    Completed {
        char_key: String,
        run_id: String,
        player: String,
        warning: Option<SimWarning>,
    },
    WeeklyPlanCompleted {
        kind: WeeklyPlanSimKind,
        char_key: String,
        result: WeeklyPlanSimResult,
    },
    Cancelled,
    Failed {
        message: String,
        details: String,
    },
}

pub struct SimRequest {
    pub simc_bin: PathBuf,
    pub root: PathBuf,
    pub parsed: ParsedSimc,
    pub sim_type: SimType,
    pub drop_ilvl: Option<u32>,
    /// Optional explicit loot-spec override applied to Droptimizer candidate pools (`DN2`).
    pub loot_spec_override: Option<String>,
    pub stages: Vec<Tag>,
    /// Pre-loaded shared catalog (used when already supplied directly, e.g. in tests).
    pub catalog: Option<Arc<RaidbotsCatalog>>,
    /// Model reload handle providing synchronized load-or-wait catalog resolution on the sim thread.
    pub reload: Option<ReloadHandle>,
}

/// Request for an isolated Weekly Plan Great Vault or Crest Upgrade simulation (`WP-F8`).
pub struct WeeklyPlanSimRequest {
    pub simc_bin: PathBuf,
    pub root: PathBuf,
    pub app_data: PathBuf,
    pub parsed: ParsedSimc,
    pub char_key: String,
    pub kind: WeeklyPlanSimKind,
    pub focus: Focus,
    pub loot_spec: Option<String>,
    pub simc_version: Option<String>,
    pub vault_items: Vec<BagItem>,
    pub upgrade_catalog: Option<Arc<UpgradeCatalog>>,
    pub catalog: Option<Arc<RaidbotsCatalog>>,
    pub reload: Option<ReloadHandle>,
}

#[cfg(windows)]
pub(crate) mod win_job {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    pub(crate) struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    // SAFETY: Standard Win32 `kernel32` Job Object and handle management APIs (`CreateJobObjectW`,
    // `SetInformationJobObject`, `AssignProcessToJobObject`, `CloseHandle`).
    unsafe extern "system" {
        fn CreateJobObjectW(lp_job_attributes: *mut c_void, lp_name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            h_job: *mut c_void,
            job_object_information_class: u32,
            lp_job_object_information: *const c_void,
            cb_job_object_information_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(h_job: *mut c_void, h_process: *mut c_void) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    pub(crate) struct WinJobObject {
        handle: *mut c_void,
    }

    // SAFETY: A Windows Job Object HANDLE is safe to send between threads; ownership is unique
    // and CloseHandle is called once in Drop.
    unsafe impl Send for WinJobObject {}

    impl WinJobObject {
        pub(crate) fn new_kill_on_close() -> Option<Self> {
            // SAFETY: Passing null security attributes and null name creates an anonymous Job Object.
            let handle = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
            if handle.is_null() {
                return None;
            }
            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: `info` is repr(C), properly sized, and valid for the call duration.
            let ok = unsafe {
                SetInformationJobObject(
                    handle,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    (&info as *const JobObjectExtendedLimitInformation).cast::<c_void>(),
                    std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
                )
            };
            if ok == 0 {
                // SAFETY: `handle` was just created and is non-null.
                unsafe {
                    CloseHandle(handle);
                }
                return None;
            }
            Some(Self { handle })
        }

        pub(crate) fn assign_child(&self, child: &Child) -> bool {
            let proc_handle = child.as_raw_handle();
            // SAFETY: Both handles are valid OS handles owned by `self` and `child`.
            unsafe { AssignProcessToJobObject(self.handle, proc_handle) != 0 }
        }
    }

    impl Drop for WinJobObject {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                // SAFETY: `self.handle` is uniquely owned and closed once on Drop.
                unsafe {
                    CloseHandle(self.handle);
                }
                self.handle = std::ptr::null_mut();
            }
        }
    }
}

/// Synchronized cancellation, commit-phase, and child process ownership state.
/// Holding this single mutex across the final cancellation check, `Command::spawn()`, and
/// child registration makes app-close orphan-child races and publish-cancel races impossible.
#[derive(Default)]
pub(crate) struct RunnerChildState {
    pub(crate) cancelled: bool,
    pub(crate) committing: bool,
    pub(crate) child: Option<Child>,
    #[cfg(windows)]
    pub(crate) job: Option<win_job::WinJobObject>,
}

pub(crate) type ChildPipes = (Option<ChildStdout>, Option<ChildStderr>);

/// Checks cancellation, spawns `cmd`, assigns it to a Windows Job Object with
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, and registers the `Child` all under the same lock.
/// Returns `Ok(None)` if already cancelled before spawn.
pub(crate) fn spawn_guarded(
    state: &Mutex<RunnerChildState>,
    cmd: &mut Command,
) -> Result<Option<ChildPipes>, String> {
    let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
    if g.cancelled {
        return Ok(None);
    }
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    #[cfg(windows)]
    {
        if let Some(job) = win_job::WinJobObject::new_kill_on_close()
            && job.assign_child(&child)
        {
            g.job = Some(job);
        }
    }
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    g.child = Some(child);
    Ok(Some((stdout, stderr)))
}

/// Marks the runner cancelled and synchronously kills + reaps any active child process.
pub(crate) fn cancel_and_reap(state: &Mutex<RunnerChildState>) {
    let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
    g.cancelled = true;
    #[cfg(windows)]
    let _job = g.job.take();
    if let Some(mut c) = g.child.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
}

fn is_cancelled(state: &Mutex<RunnerChildState>) -> bool {
    state.lock().unwrap_or_else(|e| e.into_inner()).cancelled
}

pub(crate) struct CommitGuard<'a> {
    state: &'a Mutex<RunnerChildState>,
}

impl Drop for CommitGuard<'_> {
    fn drop(&mut self) {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.committing = false;
    }
}

/// Atomically enters the commit/publish phase if not cancelled.
/// Once entered, `App::drop` will join the worker so publish completes cleanly or rolls back.
pub(crate) fn try_begin_commit(state: &Mutex<RunnerChildState>) -> Option<CommitGuard<'_>> {
    let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
    if g.cancelled {
        return None;
    }
    g.committing = true;
    Some(CommitGuard { state })
}

/// Handle for an active background SimulationCraft run.
/// Dropping this handle kills + reaps any active `simc` child process, while leaving staging
/// cleanup strictly to the worker thread so cancel never races with publish.
pub struct SimJobHandle {
    pub rx: Receiver<SimMsg>,
    state: Arc<Mutex<RunnerChildState>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl SimJobHandle {
    pub fn cancel(&self) {
        cancel_and_reap(&self.state);
    }

    pub fn is_committing(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .committing
    }

    /// Joins the worker thread if it is currently in the short publish/commit phase (used on
    /// app shutdown so atomic publish finishes or rolls back cleanly before process exit).
    pub fn join_if_committing(&mut self) {
        if self.is_committing()
            && let Some(h) = self.worker.take()
        {
            let _ = h.join();
        }
    }

    #[cfg(test)]
    pub(crate) fn from_rx_for_test(rx: Receiver<SimMsg>) -> Self {
        Self {
            rx,
            state: Arc::new(Mutex::new(RunnerChildState::default())),
            worker: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn from_parts_for_test(
        rx: Receiver<SimMsg>,
        state: Arc<Mutex<RunnerChildState>>,
        worker: Option<std::thread::JoinHandle<()>>,
    ) -> Self {
        Self { rx, state, worker }
    }
}

impl Drop for SimJobHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub fn start_local_sim(req: SimRequest, on_update: impl Fn() + Send + 'static) -> SimJobHandle {
    let (tx, rx) = channel();
    let state = Arc::new(Mutex::new(RunnerChildState::default()));

    let c_state = state.clone();

    let worker = std::thread::spawn(move || {
        run_local_sim(req, &c_state, &tx, &on_update);
        on_update();
    });

    SimJobHandle {
        rx,
        state,
        worker: Some(worker),
    }
}

/// Starts an isolated Weekly Plan Vault or Crest Upgrade sim inside `sim_job` (`WP-F8`).
pub fn start_weekly_plan_sim(
    req: WeeklyPlanSimRequest,
    on_update: impl Fn() + Send + 'static,
) -> SimJobHandle {
    let (tx, rx) = channel();
    let state = Arc::new(Mutex::new(RunnerChildState::default()));

    let c_state = state.clone();

    let worker = std::thread::spawn(move || {
        run_weekly_plan_sim(req, &c_state, &tx, &on_update);
        on_update();
    });

    SimJobHandle {
        rx,
        state,
        worker: Some(worker),
    }
}

/// Isolated output path: `<app_data>/WeeklyPlan/<class_slug>/<char_slug>/{Vault,Crests}/result.json`.
/// Never writes into `<char>/sims` or `Runs/` (`WP-F8`, `WP-N9`).
pub fn weekly_plan_result_path(
    app_data: &Path,
    char_key: &str,
    kind: WeeklyPlanSimKind,
) -> Result<PathBuf, String> {
    let base = app_data.join("WeeklyPlan");
    let mut dir = base.clone();
    for seg in char_key.split('/').filter(|s| !s.is_empty()) {
        dir = dir.join(safe_slug(seg)?);
    }
    if dir == base {
        return Err("empty character key for weekly plan result".into());
    }
    Ok(dir.join(kind.folder_name()).join("result.json"))
}

/// Atomically publishes a `WeeklyPlanSimResult` strictly under
/// `<app_data>/WeeklyPlan/<char_key>/{Vault,Crests}/result.json` (`WP-F8`, `WP-N9`).
pub fn publish_weekly_plan_result(
    app_data: &Path,
    result: &WeeklyPlanSimResult,
) -> Result<PathBuf, String> {
    let dst = weekly_plan_result_path(app_data, &result.char_key, result.kind)?;
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create weekly plan dir {}: {e}", parent.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(result)
        .map_err(|e| format!("serialize weekly plan result: {e}"))?;
    write_atomic_bytes(&dst, &bytes)?;
    Ok(dst)
}

static RUN_ID_SEQ: AtomicU64 = AtomicU64::new(0);

/// Generates a collision-safe, lowercase ASCII run ID unique across rapid runs and multiple
/// app instances on case-insensitive Windows/macOS filesystems.
pub fn generate_run_id(sim_type: SimType) -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = RUN_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    format!("local_{}_{millis}_{pid:x}_{seq:x}", sim_type.slug())
}

/// Reads output chunks incrementally, splitting on `\r` OR `\n` (collapsing `\r\n`) so SimC
/// progress updates stream live during simulation, while enforcing `MAX_STAGE_LOG_LINE_BYTES`
/// incrementally so unbounded single-line output can never allocate unbounded memory.
fn drain_lossy_lines<R: Read, F: FnMut(String)>(mut reader: R, mut on_line: F) {
    let mut buf = [0u8; 4096];
    let mut raw: Vec<u8> = Vec::new();
    let mut truncated = false;
    let mut prev_was_cr = false;

    let emit = |raw: &mut Vec<u8>, truncated: &mut bool, on_line: &mut F| {
        let mut s = String::from_utf8_lossy(raw).into_owned();
        if *truncated {
            s.push('…');
        }
        raw.clear();
        *truncated = false;
        on_line(s);
    };

    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                for &b in &buf[..n] {
                    if b == b'\n' {
                        if prev_was_cr {
                            prev_was_cr = false;
                            continue;
                        }
                        emit(&mut raw, &mut truncated, &mut on_line);
                    } else if b == b'\r' {
                        emit(&mut raw, &mut truncated, &mut on_line);
                        prev_was_cr = true;
                    } else {
                        prev_was_cr = false;
                        if raw.len() < MAX_STAGE_LOG_LINE_BYTES {
                            raw.push(b);
                        } else {
                            truncated = true;
                        }
                    }
                }
            }
            Err(_) => break,
        }
    }
    if !raw.is_empty() || truncated {
        emit(&mut raw, &mut truncated, &mut on_line);
    }
}

enum StageRunOutcome {
    Done(std::process::ExitStatus),
    Cancelled,
    Failed(String),
}

/// Maximum log lines retained in memory per stage run to prevent OOM on noisy/broken `simc`.
const MAX_STAGE_LOG_LINES: usize = 256;
/// Maximum byte length retained per log line.
const MAX_STAGE_LOG_LINE_BYTES: usize = 4096;

fn push_bounded_log_line(buf: &mut VecDeque<String>, mut line: String) {
    if line.len() > MAX_STAGE_LOG_LINE_BYTES {
        let mut cut = MAX_STAGE_LOG_LINE_BYTES;
        while cut > 0 && !line.is_char_boundary(cut) {
            cut -= 1;
        }
        line.truncate(cut);
        line.push('…');
    }
    if buf.len() >= MAX_STAGE_LOG_LINES {
        buf.pop_front();
    }
    buf.push_back(line);
}

#[allow(clippy::too_many_arguments)]
fn run_single_stage(
    simc_bin: &Path,
    args: &[String],
    stage_num: usize,
    total_stages: usize,
    stage_label: &str,
    started: Instant,
    state: &Arc<Mutex<RunnerChildState>>,
    log_lines: &mut Vec<String>,
    tx: &Sender<SimMsg>,
    on_update: &dyn Fn(),
) -> StageRunOutcome {
    let mut cmd = Command::new(simc_bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(crate::engine_mgr::CREATE_NO_WINDOW);
    }

    let (stdout, stderr) = match spawn_guarded(state, &mut cmd) {
        Ok(Some(pipes)) => pipes,
        Ok(None) => return StageRunOutcome::Cancelled,
        Err(e) => {
            return StageRunOutcome::Failed(format!(
                "failed to launch {}: {e}",
                simc_bin.display()
            ));
        }
    };

    let shared_log: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    let t_out = stdout.map(|out| {
        let sl = shared_log.clone();
        std::thread::spawn(move || {
            drain_lossy_lines(out, |line| {
                if let Ok(mut g) = sl.lock() {
                    push_bounded_log_line(&mut g, line);
                }
            });
        })
    });
    let t_err = stderr.map(|err| {
        let sl = shared_log.clone();
        std::thread::spawn(move || {
            drain_lossy_lines(err, |line| {
                if let Ok(mut g) = sl.lock() {
                    push_bounded_log_line(&mut g, line);
                }
            });
        })
    });

    let outcome = loop {
        enum PollStep {
            Exited(std::process::ExitStatus),
            Running,
            Cancelled,
            Err(String),
        }
        let step = {
            let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
            if g.cancelled {
                #[cfg(windows)]
                let _job = g.job.take();
                if let Some(mut c) = g.child.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                PollStep::Cancelled
            } else if let Some(c) = g.child.as_mut() {
                match c.try_wait() {
                    Ok(Some(st)) => {
                        g.child = None;
                        #[cfg(windows)]
                        let _job = g.job.take();
                        PollStep::Exited(st)
                    }
                    Ok(None) => PollStep::Running,
                    Err(e) => {
                        #[cfg(windows)]
                        let _job = g.job.take();
                        if let Some(mut c) = g.child.take() {
                            let _ = c.kill();
                            let _ = c.wait();
                        }
                        PollStep::Err(format!("wait simc error: {e}"))
                    }
                }
            } else {
                PollStep::Cancelled
            }
        };

        match step {
            PollStep::Exited(st) => break StageRunOutcome::Done(st),
            PollStep::Cancelled => break StageRunOutcome::Cancelled,
            PollStep::Err(e) => break StageRunOutcome::Failed(e),
            PollStep::Running => {
                let tail = shared_log
                    .lock()
                    .map(|g| {
                        let start = g.len().saturating_sub(40);
                        g.iter().skip(start).cloned().collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let _ = tx.send(SimMsg::Progress {
                    stage_idx: stage_num,
                    stage_total: total_stages,
                    stage_label: stage_label.to_string(),
                    elapsed_secs: started.elapsed().as_secs(),
                    log_tail: tail,
                });
                on_update();
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        }
    };

    // Do not block on pipe reader threads when cancelled (a grandchild may inherit stdio handles).
    if !matches!(outcome, StageRunOutcome::Cancelled) {
        if let Some(h) = t_out {
            let _ = h.join();
        }
        if let Some(h) = t_err {
            let _ = h.join();
        }
    }
    if let Ok(g) = shared_log.lock() {
        log_lines.extend(g.iter().cloned());
        if log_lines.len() > MAX_STAGE_LOG_LINES {
            let drop_n = log_lines.len() - MAX_STAGE_LOG_LINES;
            log_lines.drain(..drop_n);
        }
    }
    outcome
}

/// Publishes `.simc`, optional `_meta.json`, and all staged JSON outputs for a newly completed
/// local sim run. Rolls back every file written by this call if any step fails so partial or
/// orphaned run files are never left behind.
pub(crate) fn publish_sim_run(
    sims_dir: &Path,
    out_dir: &Path,
    run_id: &str,
    simc_body: &str,
    meta: &[GeneratedMetaEntry],
    staged_outputs: &BTreeMap<Tag, PathBuf>,
) -> Result<(), String> {
    let mut ops = Vec::with_capacity(2 + staged_outputs.len());
    ops.push(BatchOp::WriteBytes {
        dst: sims_dir.join(format!("{run_id}.simc")),
        bytes: simc_body.as_bytes().to_vec(),
    });
    if !meta.is_empty() {
        let bytes =
            serde_json::to_vec_pretty(meta).map_err(|e| format!("serialize meta json: {e}"))?;
        ops.push(BatchOp::WriteBytes {
            dst: sims_dir.join(format!("{run_id}_meta.json")),
            bytes,
        });
    }
    for (tag, src) in staged_outputs {
        ops.push(BatchOp::ReplaceFile {
            src: src.clone(),
            dst: out_dir.join(format!("{run_id}_{}.json", tag.code())),
        });
    }
    commit_batch(&ops)
}

enum CatalogResolve {
    Ready(Option<Arc<RaidbotsCatalog>>),
    Cancelled,
    Failed(String),
}

/// Resolves the shared `RaidbotsCatalog` on the sim worker thread with load-or-wait semantics
/// so Top Gear never skips unique-equipped / embellishment limits while the 53 MB catalog loads,
/// and still enforces `rb_equippable-items.json` item metadata even if `rb_instances.json` is
/// missing or unparseable.
fn resolve_catalog_for_sim(req: &SimRequest, state: &Mutex<RunnerChildState>) -> CatalogResolve {
    if !matches!(req.sim_type, SimType::TopGear | SimType::Droptimizer) {
        return CatalogResolve::Ready(None);
    }
    let check_droptimizer_instances = |cat: Arc<RaidbotsCatalog>| {
        if req.sim_type == SimType::Droptimizer && !cat.has_instances() {
            CatalogResolve::Failed(format!(
                "Raidbots instance data unavailable: {}",
                cat.instances_error()
                    .unwrap_or("rb_instances.json is missing")
            ))
        } else {
            CatalogResolve::Ready(Some(cat))
        }
    };
    if let Some(ref cat) = req.catalog {
        return check_droptimizer_instances(Arc::clone(cat));
    }
    if let Some(ref reload) = req.reload {
        return match reload.wait_or_load_catalog(&req.root, || is_cancelled(state)) {
            Ok(Some(cat)) => check_droptimizer_instances(cat),
            Ok(None) => CatalogResolve::Ready(None),
            Err(_) if is_cancelled(state) => CatalogResolve::Cancelled,
            Err(e) => {
                if req.sim_type == SimType::Droptimizer {
                    CatalogResolve::Failed(e)
                } else {
                    CatalogResolve::Ready(None)
                }
            }
        };
    }
    let rb_dir = req.root.join("shared").join("raidbots");
    if !rb_dir.join("rb_equippable-items.json").is_file() {
        return CatalogResolve::Ready(None);
    }
    match RaidbotsCatalog::from_dir_resilient(&rb_dir).map(Arc::new) {
        Ok(cat) => check_droptimizer_instances(cat),
        Err(e) if req.sim_type == SimType::Droptimizer => CatalogResolve::Failed(e),
        Err(_) => CatalogResolve::Ready(None),
    }
}

fn run_local_sim(
    req: SimRequest,
    state: &Arc<Mutex<RunnerChildState>>,
    tx: &Sender<SimMsg>,
    on_update: &dyn Fn(),
) {
    if let SpecSimSupport::UnsupportedHealer {
        spec_display,
        message,
    } = check_spec_sim_support(&req.parsed)
    {
        let _ = tx.send(SimMsg::Failed {
            message,
            details: format!(
                "Pre-flight spec guard blocked unsupported healer sim before spawning simc: {spec_display}"
            ),
        });
        return;
    }

    let class_slug = match req.parsed.class_slug() {
        Ok(s) => s,
        Err(e) => {
            let _ = tx.send(SimMsg::Failed {
                message: copy::ERR_INVALID_SIMC.into(),
                details: e,
            });
            return;
        }
    };
    let char_slug = match req.parsed.char_slug() {
        Ok(s) => s,
        Err(e) => {
            let _ = tx.send(SimMsg::Failed {
                message: copy::ERR_INVALID_SIMC.into(),
                details: e,
            });
            return;
        }
    };
    let stages = normalize_stages_for_class(&req.parsed.class_token, &req.stages);

    let catalog_arc = match resolve_catalog_for_sim(&req, state) {
        CatalogResolve::Ready(opt) => opt,
        CatalogResolve::Cancelled => {
            let _ = tx.send(SimMsg::Cancelled);
            return;
        }
        CatalogResolve::Failed(e) => {
            let _ = tx.send(SimMsg::Failed {
                message: e.clone(),
                details: e,
            });
            return;
        }
    };
    let empty_item_meta = HashMap::new();
    let item_meta_ref = catalog_arc
        .as_deref()
        .map(RaidbotsCatalog::item_meta_map)
        .unwrap_or(&empty_item_meta);
    let effective_loot_spec = req
        .loot_spec_override
        .as_deref()
        .or(req.parsed.loot_spec.as_deref())
        .unwrap_or(&req.parsed.spec);
    let droptimizer_pool: Option<DroptimizerPool> = if req.sim_type == SimType::Droptimizer {
        catalog_arc
            .as_deref()
            .map(|cat| cat.droptimizer_pool_for_spec(&req.parsed, effective_loot_spec))
    } else {
        None
    };

    let mut generated = match generate_simc_input_with_meta(
        &req.parsed,
        req.sim_type,
        req.drop_ilvl,
        item_meta_ref,
        droptimizer_pool.as_ref(),
    ) {
        Ok(g) => g,
        Err(e) => {
            let _ = tx.send(SimMsg::Failed {
                message: e.clone(),
                details: e,
            });
            return;
        }
    };
    // Record effective loot spec in generated Droptimizer `.simc` so Weekly Plan M+ EV
    // recognizes the exact loot spec that was simmed (`DN2`, `DN4`).
    if req.sim_type == SimType::Droptimizer && !effective_loot_spec.is_empty() {
        generated.simc_body = format!("# loot_spec={effective_loot_spec}\n{}", generated.simc_body);
    }

    let run_id = generate_run_id(req.sim_type);
    let sims_dir = req.root.join(&class_slug).join(&char_slug).join("sims");
    let out_dir = sims_dir.join("out");
    if let Err(e) = fs::create_dir_all(&out_dir) {
        let _ = tx.send(SimMsg::Failed {
            message: copy::ERR_SIM_PROCESS.into(),
            details: format!("create output dir {}: {e}", out_dir.display()),
        });
        return;
    }

    // Worker-only RAII cleanup: UI cancel never deletes staging out from under the worker.
    let staging_guard = match StagingDir::create(&sims_dir, "run-stage") {
        Ok(s) => s,
        Err(e) => {
            let _ = tx.send(SimMsg::Failed {
                message: copy::ERR_SIM_PROCESS.into(),
                details: e,
            });
            return;
        }
    };
    let staging_dir = staging_guard.path().to_path_buf();

    let input_path = staging_dir.join(format!("{run_id}.simc"));
    if let Err(e) = fs::write(&input_path, &generated.simc_body) {
        let _ = tx.send(SimMsg::Failed {
            message: copy::ERR_SIM_PROCESS.into(),
            details: format!("write input simc: {e}"),
        });
        return;
    }

    // Always use the trusted built-in DungeonRoute template rather than arbitrary workspace files.
    let route_file = if stages.contains(&Tag::Route) {
        let rf = staging_dir.join("route_stage.simc");
        let ilvl = req.parsed.avg_ilvl.unwrap_or(330).max(200);
        if let Err(e) = fs::write(&rf, default_route_simc(ilvl)) {
            let _ = tx.send(SimMsg::Failed {
                message: copy::ERR_SIM_PROCESS.into(),
                details: format!("write route stage: {e}"),
            });
            return;
        }
        Some(rf)
    } else {
        None
    };

    let started = Instant::now();
    let mut staged_outputs: BTreeMap<Tag, PathBuf> = BTreeMap::new();
    let mut log_lines: Vec<String> = vec![format!(
        "Prepared {} run ({} profileset{}, {} stage{})",
        req.sim_type.label(),
        generated.profileset_count,
        if generated.profileset_count == 1 {
            ""
        } else {
            "s"
        },
        stages.len(),
        if stages.len() == 1 { "" } else { "s" },
    )];
    let total_stages = stages.len();

    for (idx, &tag) in stages.iter().enumerate() {
        if is_cancelled(state) {
            let _ = tx.send(SimMsg::Cancelled);
            return;
        }
        let stage_num = idx + 1;
        let stage_label = tag.long().to_string();
        let _ = tx.send(SimMsg::Progress {
            stage_idx: stage_num,
            stage_total: total_stages,
            stage_label: stage_label.clone(),
            elapsed_secs: started.elapsed().as_secs(),
            log_tail: tail_lines(&log_lines, 40),
        });
        on_update();

        let json2_stage = staging_dir.join(format!("{run_id}_{}.json", tag.code()));
        let args = build_stage_args(
            &input_path,
            tag,
            route_file.as_deref(),
            &json2_stage,
            req.sim_type,
            &req.parsed.class_token,
        );
        match run_single_stage(
            &req.simc_bin,
            &args,
            stage_num,
            total_stages,
            &stage_label,
            started,
            state,
            &mut log_lines,
            tx,
            on_update,
        ) {
            StageRunOutcome::Cancelled => {
                let _ = tx.send(SimMsg::Cancelled);
                return;
            }
            StageRunOutcome::Failed(details) => {
                let _ = tx.send(SimMsg::Failed {
                    message: copy::ERR_SIM_PROCESS.into(),
                    details,
                });
                return;
            }
            StageRunOutcome::Done(st) => {
                if is_cancelled(state) {
                    let _ = tx.send(SimMsg::Cancelled);
                    return;
                }
                if !st.success() || !json2_stage.is_file() {
                    let details = format!(
                        "Stage {} ({}) exited with {st}\n{}",
                        tag.long(),
                        tag.code(),
                        tail_lines(&log_lines, 60).join("\n")
                    );
                    let _ = tx.send(SimMsg::Failed {
                        message: copy::ERR_SIM_PROCESS.into(),
                        details,
                    });
                    return;
                }
                if let Err(parse_err) = engine::simc_json::read_stage(&json2_stage) {
                    let details = format!(
                        "Stage {} ({}) produced invalid JSON2 output: {parse_err}\n{}",
                        tag.long(),
                        tag.code(),
                        tail_lines(&log_lines, 60).join("\n")
                    );
                    let _ = tx.send(SimMsg::Failed {
                        message: copy::ERR_SIM_PROCESS.into(),
                        details,
                    });
                    return;
                }
                staged_outputs.insert(tag, json2_stage);
            }
        }
    }

    // Top Gear Pass 2: combine top single-slot winners across distinct slots.
    let mut pass2_warning: Option<SimWarning> = None;
    if req.sim_type == SimType::TopGear && !is_cancelled(state) {
        let mut pass1_parsed = Vec::new();
        for (&tag, path) in &staged_outputs {
            if let Ok(st) = engine::simc_json::read_stage(path) {
                pass1_parsed.push((tag, st));
            }
        }
        if let Some(combo_gen) = build_top_gear_combo_pass_with_meta(
            &req.parsed,
            &generated.meta,
            &pass1_parsed,
            4,
            12,
            item_meta_ref,
        ) {
            log_lines.push(format!(
                "Pass 2: evaluating {} Top Gear multi-slot combination{}",
                combo_gen.profileset_count,
                if combo_gen.profileset_count == 1 {
                    ""
                } else {
                    "s"
                }
            ));
            let combo_input = staging_dir.join(format!("{run_id}_combos.simc"));
            if let Err(e) = fs::write(&combo_input, &combo_gen.simc_body) {
                log_lines.push(format!("Pass 2 skipped: write combo input failed: {e}"));
                pass2_warning = Some(SimWarning {
                    summary: "Top Gear Pass 2 (multi-slot combos) failed; saved single-slot Pass 1 results.".into(),
                    log_tail: tail_lines(&log_lines, 20),
                });
            } else {
                let mut combo_err: Option<String> = None;
                let mut combo_outputs: BTreeMap<Tag, PathBuf> = BTreeMap::new();
                for (idx, &tag) in stages.iter().enumerate() {
                    if is_cancelled(state) {
                        let _ = tx.send(SimMsg::Cancelled);
                        return;
                    }
                    let stage_num = idx + 1;
                    let stage_label = format!("{} (Pass 2: Combos)", tag.long());
                    let json2_combo =
                        staging_dir.join(format!("{run_id}_combo_{}.json", tag.code()));
                    let args = build_stage_args(
                        &combo_input,
                        tag,
                        route_file.as_deref(),
                        &json2_combo,
                        SimType::TopGear,
                        &req.parsed.class_token,
                    );
                    match run_single_stage(
                        &req.simc_bin,
                        &args,
                        stage_num,
                        total_stages,
                        &stage_label,
                        started,
                        state,
                        &mut log_lines,
                        tx,
                        on_update,
                    ) {
                        StageRunOutcome::Cancelled => {
                            let _ = tx.send(SimMsg::Cancelled);
                            return;
                        }
                        StageRunOutcome::Failed(details) => {
                            combo_err = Some(format!("Pass 2 {} failed: {details}", tag.long()));
                            break;
                        }
                        StageRunOutcome::Done(st) if st.success() && json2_combo.is_file() => {
                            combo_outputs.insert(tag, json2_combo);
                        }
                        StageRunOutcome::Done(st) => {
                            combo_err = Some(format!("Pass 2 {} exited with {st}", tag.long()));
                            break;
                        }
                    }
                }
                if let Some(reason) = combo_err {
                    log_lines.push(reason);
                    pass2_warning = Some(SimWarning {
                        summary: "Top Gear Pass 2 (multi-slot combos) failed; saved single-slot Pass 1 results.".into(),
                        log_tail: tail_lines(&log_lines, 20),
                    });
                } else {
                    match merge_pass2_staged_outputs_cancellable(
                        &staging_dir,
                        &run_id,
                        &mut staged_outputs,
                        &combo_outputs,
                        || is_cancelled(state),
                    ) {
                        Pass2MergeResult::Merged => {
                            if let Some(pos) = combo_gen
                                .simc_body
                                .find("# Nem Sim Coach — Top Gear (Pass 2")
                            {
                                generated.simc_body.push('\n');
                                generated.simc_body.push_str(&combo_gen.simc_body[pos..]);
                            }
                        }
                        Pass2MergeResult::Cancelled => {
                            let _ = tx.send(SimMsg::Cancelled);
                            return;
                        }
                        Pass2MergeResult::Failed(reason) => {
                            log_lines.push(format!("Pass 2 merge failed: {reason}"));
                            pass2_warning = Some(SimWarning {
                                summary: "Top Gear Pass 2 (multi-slot combos) failed to merge; saved single-slot Pass 1 results.".into(),
                                log_tail: tail_lines(&log_lines, 20),
                            });
                        }
                    }
                }
            }
        }
    }

    // Lock before publish: if cancelled, abort before writing any file; otherwise mark committing
    // so shutdown joins cleanly while publish completes or rolls back.
    let Some(_commit_guard) = try_begin_commit(state) else {
        let _ = tx.send(SimMsg::Cancelled);
        return;
    };

    if let Err(details) = publish_sim_run(
        &sims_dir,
        &out_dir,
        &run_id,
        &generated.simc_body,
        &generated.meta,
        &staged_outputs,
    ) {
        let _ = tx.send(SimMsg::Failed {
            message: copy::ERR_SIM_PROCESS.into(),
            details,
        });
        return;
    }

    let _ = tx.send(SimMsg::Completed {
        char_key: format!("{class_slug}/{char_slug}"),
        run_id,
        player: req.parsed.character_name,
        warning: pass2_warning,
    });
}

fn resolve_catalog_for_weekly_plan(
    root: &Path,
    catalog: Option<&Arc<RaidbotsCatalog>>,
    reload: Option<&ReloadHandle>,
    state: &Mutex<RunnerChildState>,
) -> CatalogResolve {
    if let Some(cat) = catalog {
        return CatalogResolve::Ready(Some(Arc::clone(cat)));
    }
    if let Some(rh) = reload {
        return match rh.wait_or_load_catalog(root, || is_cancelled(state)) {
            Ok(opt) => CatalogResolve::Ready(opt),
            Err(_) if is_cancelled(state) => CatalogResolve::Cancelled,
            Err(_) => CatalogResolve::Ready(None),
        };
    }
    let rb_dir = root.join("shared").join("raidbots");
    if !rb_dir.join("rb_equippable-items.json").is_file() {
        return CatalogResolve::Ready(None);
    }
    match RaidbotsCatalog::from_dir_resilient(&rb_dir).map(Arc::new) {
        Ok(cat) => CatalogResolve::Ready(Some(cat)),
        Err(_) => CatalogResolve::Ready(None),
    }
}

/// Runs an isolated Weekly Plan Great Vault or Crest Upgrade sim and publishes atomically to
/// `<app_data>/WeeklyPlan/<char_key>/{Vault,Crests}/result.json`, emitting ONLY
/// `SimMsg::WeeklyPlanCompleted` (never `SimMsg::Completed`, never writing `sims/` or `Runs/`).
fn run_weekly_plan_sim(
    req: WeeklyPlanSimRequest,
    state: &Arc<Mutex<RunnerChildState>>,
    tx: &Sender<SimMsg>,
    on_update: &dyn Fn(),
) {
    if let SpecSimSupport::UnsupportedHealer {
        spec_display,
        message,
    } = check_spec_sim_support(&req.parsed)
    {
        let _ = tx.send(SimMsg::Failed {
            message,
            details: format!(
                "Pre-flight spec guard blocked unsupported healer sim before spawning simc: {spec_display}"
            ),
        });
        return;
    }

    let raw_stages = match req.focus {
        Focus::MPlus => vec![Tag::Route],
        Focus::Raid => vec![Tag::T1],
        Focus::Both => vec![Tag::Route, Tag::T1],
    };
    let stages = normalize_stages_for_class(&req.parsed.class_token, &raw_stages);
    let input_fingerprint = match req.kind {
        WeeklyPlanSimKind::Vault => {
            vault_input_fingerprint(&req.parsed, &req.vault_items, req.focus)
        }
        WeeklyPlanSimKind::Crests => crest_input_fingerprint(&req.parsed, req.focus),
    };

    let (simc_body, skipped_choices, specs) = match req.kind {
        WeeklyPlanSimKind::Vault => {
            let catalog_arc = match resolve_catalog_for_weekly_plan(
                &req.root,
                req.catalog.as_ref(),
                req.reload.as_ref(),
                state,
            ) {
                CatalogResolve::Ready(opt) => opt,
                CatalogResolve::Cancelled => {
                    let _ = tx.send(SimMsg::Cancelled);
                    return;
                }
                CatalogResolve::Failed(e) => {
                    let _ = tx.send(SimMsg::Failed {
                        message: e.clone(),
                        details: e,
                    });
                    return;
                }
            };
            let empty_meta = HashMap::new();
            let item_meta_ref = catalog_arc
                .as_deref()
                .map(RaidbotsCatalog::item_meta_map)
                .unwrap_or(&empty_meta);
            let generated = generate_vault_sim_input(&req.parsed, &req.vault_items, item_meta_ref);
            let specs: Vec<WeeklyPlanProfilesetSpec> = generated
                .meta
                .iter()
                .map(|m| WeeklyPlanProfilesetSpec {
                    profileset_name: m.name.clone(),
                    label: m.item.clone(),
                    slot: m.slot.clone(),
                    item_id: m.id,
                    cost: 0,
                    currency_id: 0,
                })
                .collect();
            (generated.simc_body, generated.skipped_choices, specs)
        }
        WeeklyPlanSimKind::Crests => {
            let Some(ref upg_cat) = req.upgrade_catalog else {
                let msg = "Upgrade track data (rb_bonuses.json) is required for Crest Upgrade sims. Click Download Raidbots Data to fetch it.";
                let _ = tx.send(SimMsg::Failed {
                    message: msg.into(),
                    details: msg.into(),
                });
                return;
            };
            let generated = generate_crest_sim_input(&req.parsed, upg_cat);
            let specs: Vec<WeeklyPlanProfilesetSpec> = generated
                .candidates
                .iter()
                .map(|c| WeeklyPlanProfilesetSpec {
                    profileset_name: c.profileset_name.clone(),
                    label: c.label.clone(),
                    slot: c.slot.clone(),
                    item_id: c.item_id,
                    cost: c.cost,
                    currency_id: c.currency_id,
                })
                .collect();
            (generated.simc_body, Vec::new(), specs)
        }
    };

    // If zero legal profilesets remain (e.g. all Vault choices skipped for missing ItemMeta or
    // legality, or all equipped gear is max 6/6), publish result directly without spawning simc.
    if specs.is_empty() {
        let result = build_weekly_plan_sim_result(
            req.kind,
            req.char_key.clone(),
            ymd(SystemTime::now()),
            req.focus,
            input_fingerprint,
            req.simc_version,
            req.loot_spec,
            skipped_choices,
            &specs,
            &BTreeMap::new(),
        );
        let Some(_commit_guard) = try_begin_commit(state) else {
            let _ = tx.send(SimMsg::Cancelled);
            return;
        };
        if let Err(details) = publish_weekly_plan_result(&req.app_data, &result) {
            let _ = tx.send(SimMsg::Failed {
                message: copy::ERR_SIM_PROCESS.into(),
                details,
            });
            return;
        }
        let _ = tx.send(SimMsg::WeeklyPlanCompleted {
            kind: req.kind,
            char_key: req.char_key,
            result,
        });
        return;
    }

    let wp_root = req.app_data.join("WeeklyPlan");
    if let Err(e) = fs::create_dir_all(&wp_root) {
        let _ = tx.send(SimMsg::Failed {
            message: copy::ERR_SIM_PROCESS.into(),
            details: format!(
                "create WeeklyPlan staging parent {}: {e}",
                wp_root.display()
            ),
        });
        return;
    }
    let staging_guard = match StagingDir::create(&wp_root, "wp-stage") {
        Ok(s) => s,
        Err(e) => {
            let _ = tx.send(SimMsg::Failed {
                message: copy::ERR_SIM_PROCESS.into(),
                details: e,
            });
            return;
        }
    };
    let staging_dir = staging_guard.path().to_path_buf();
    let input_path = staging_dir.join("weekly_plan.simc");
    if let Err(e) = fs::write(&input_path, &simc_body) {
        let _ = tx.send(SimMsg::Failed {
            message: copy::ERR_SIM_PROCESS.into(),
            details: format!("write weekly plan simc: {e}"),
        });
        return;
    }

    let route_file = if stages.contains(&Tag::Route) {
        let rf = staging_dir.join("route_stage.simc");
        let ilvl = req.parsed.avg_ilvl.unwrap_or(330).max(200);
        if let Err(e) = fs::write(&rf, default_route_simc(ilvl)) {
            let _ = tx.send(SimMsg::Failed {
                message: copy::ERR_SIM_PROCESS.into(),
                details: format!("write route stage: {e}"),
            });
            return;
        }
        Some(rf)
    } else {
        None
    };

    let started = Instant::now();
    let mut parsed_stages: BTreeMap<Tag, engine::simc_json::Stage> = BTreeMap::new();
    let mut log_lines: Vec<String> = vec![format!(
        "Prepared Weekly Plan {} sim ({} profileset{}, {} stage{})",
        req.kind.label(),
        specs.len(),
        if specs.len() == 1 { "" } else { "s" },
        stages.len(),
        if stages.len() == 1 { "" } else { "s" },
    )];
    let total_stages = stages.len();

    for (idx, &tag) in stages.iter().enumerate() {
        if is_cancelled(state) {
            let _ = tx.send(SimMsg::Cancelled);
            return;
        }
        let stage_num = idx + 1;
        let stage_label = format!("{} ({})", req.kind.label(), tag.long());
        let _ = tx.send(SimMsg::Progress {
            stage_idx: stage_num,
            stage_total: total_stages,
            stage_label: stage_label.clone(),
            elapsed_secs: started.elapsed().as_secs(),
            log_tail: tail_lines(&log_lines, 40),
        });
        on_update();

        let json2_stage = staging_dir.join(format!("wp_{}.json", tag.code()));
        let args = build_stage_args(
            &input_path,
            tag,
            route_file.as_deref(),
            &json2_stage,
            SimType::TopGear,
            &req.parsed.class_token,
        );
        match run_single_stage(
            &req.simc_bin,
            &args,
            stage_num,
            total_stages,
            &stage_label,
            started,
            state,
            &mut log_lines,
            tx,
            on_update,
        ) {
            StageRunOutcome::Cancelled => {
                let _ = tx.send(SimMsg::Cancelled);
                return;
            }
            StageRunOutcome::Failed(details) => {
                let _ = tx.send(SimMsg::Failed {
                    message: copy::ERR_SIM_PROCESS.into(),
                    details,
                });
                return;
            }
            StageRunOutcome::Done(st) => {
                if is_cancelled(state) {
                    let _ = tx.send(SimMsg::Cancelled);
                    return;
                }
                if !st.success() || !json2_stage.is_file() {
                    let details = format!(
                        "Weekly Plan {} stage {} exited with {st}\n{}",
                        req.kind.label(),
                        tag.long(),
                        tail_lines(&log_lines, 60).join("\n")
                    );
                    let _ = tx.send(SimMsg::Failed {
                        message: copy::ERR_SIM_PROCESS.into(),
                        details,
                    });
                    return;
                }
                match engine::simc_json::read_stage(&json2_stage) {
                    Ok(stage) => {
                        parsed_stages.insert(tag, stage);
                    }
                    Err(parse_err) => {
                        let details = format!(
                            "Weekly Plan {} stage {} produced invalid JSON2 output: {parse_err}",
                            req.kind.label(),
                            tag.long()
                        );
                        let _ = tx.send(SimMsg::Failed {
                            message: copy::ERR_SIM_PROCESS.into(),
                            details,
                        });
                        return;
                    }
                }
            }
        }
    }

    let result = build_weekly_plan_sim_result(
        req.kind,
        req.char_key.clone(),
        ymd(SystemTime::now()),
        req.focus,
        input_fingerprint,
        req.simc_version,
        req.loot_spec,
        skipped_choices,
        &specs,
        &parsed_stages,
    );

    let Some(_commit_guard) = try_begin_commit(state) else {
        let _ = tx.send(SimMsg::Cancelled);
        return;
    };

    if let Err(details) = publish_weekly_plan_result(&req.app_data, &result) {
        let _ = tx.send(SimMsg::Failed {
            message: copy::ERR_SIM_PROCESS.into(),
            details,
        });
        return;
    }

    let _ = tx.send(SimMsg::WeeklyPlanCompleted {
        kind: req.kind,
        char_key: req.char_key,
        result,
    });
}

fn tail_lines(lines: &[String], max: usize) -> Vec<String> {
    let start = lines.len().saturating_sub(max);
    lines[start..].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine::simc_profile::{parse_simc_text, safe_slug};
    use std::collections::HashSet;

    const SAMPLE_ROGUE: &str = r#"
# Nemreaper - Subtlety - 2026-12-06 14:08 - US/Tichondrius
rogue="Nemreaper"
level=90
spec=subtlety
talents=CUQA5HmDzx68KWyrW
# Chosen Bloodslayer's Spirit Shroud (334)
head=,id=271510,bonus_id=6652/12854
# Pendant of Malefic Fury (341)
neck=,id=251142,gem_id=240983
### Gear from Bags
#
# Speakeasy Shroud (328)
# back=,id=251132,bonus_id=12843/6652
#
# Signet of Testing (334)
# finger1=,id=251136,bonus_id=6652
"#;

    #[test]
    fn guarded_spawn_and_cancel_eliminates_orphan_race() {
        let state = Arc::new(Mutex::new(RunnerChildState::default()));
        cancel_and_reap(&state);
        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.args(["/C", "echo should_not_run"]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", "echo should_not_run"]);
            c
        };
        assert!(spawn_guarded(&state, &mut cmd).unwrap().is_none());
        assert!(state.lock().unwrap().child.is_none());

        for _ in 0..4 {
            let st = Arc::new(Mutex::new(RunnerChildState::default()));
            let st_spawn = st.clone();
            let h = std::thread::spawn(move || {
                let mut cmd = if cfg!(windows) {
                    let mut c = Command::new("ping");
                    c.args(["-n", "6", "127.0.0.1"]);
                    #[cfg(windows)]
                    {
                        use std::os::windows::process::CommandExt;
                        c.creation_flags(crate::engine_mgr::CREATE_NO_WINDOW);
                    }
                    c
                } else {
                    let mut c = Command::new("sleep");
                    c.arg("6");
                    c
                };
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                let _ = spawn_guarded(&st_spawn, &mut cmd);
            });
            std::thread::sleep(std::time::Duration::from_millis(15));
            cancel_and_reap(&st);
            h.join().unwrap();
            let g = st.lock().unwrap();
            assert!(g.cancelled);
            assert!(g.child.is_none());
        }
    }

    #[test]
    fn local_run_ids_are_unique_within_same_second() {
        let a = generate_run_id(SimType::TopGear);
        let b = generate_run_id(SimType::TopGear);
        assert_ne!(a, b);
        assert!(a.starts_with("local_topgear_"));
        assert!(safe_slug(&a).is_ok());
    }

    #[test]
    fn s12_lossy_line_reader_keeps_lines_after_invalid_utf8_bytes() {
        let data: &[u8] =
            b"first valid line\nbad \xff\xfe bytes\r\nthird valid line\nfourth without newline";
        let mut lines = Vec::new();
        drain_lossy_lines(data, |l| lines.push(l));
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], "first valid line");
        assert!(lines[1].starts_with("bad "));
        assert!(lines[1].contains('\u{FFFD}'));
        assert!(lines[1].ends_with(" bytes"));
        assert_eq!(lines[2], "third valid line");
        assert_eq!(lines[3], "fourth without newline");
    }

    #[test]
    fn sim3_run_local_sim_preflight_blocks_healer_before_spawn() {
        let healer =
            parse_simc_text("priest=\"Mercy\"\nlevel=90\nspec=holy\nhead=,id=100,ilevel=330\n")
                .unwrap();
        let (tx, rx) = channel();
        let state = Arc::new(Mutex::new(RunnerChildState::default()));
        run_local_sim(
            SimRequest {
                simc_bin: PathBuf::from("nonexistent_simc_binary_should_not_run"),
                root: std::env::temp_dir(),
                parsed: healer,
                sim_type: SimType::QuickSim,
                drop_ilvl: None,
                loot_spec_override: None,
                stages: vec![Tag::T1],
                catalog: None,
                reload: None,
            },
            &state,
            &tx,
            &|| {},
        );
        match rx.try_recv().expect("expected pre-flight failure message") {
            SimMsg::Failed { message, details } => {
                assert!(message.contains("Holy Priest"));
                assert!(message.contains("Questionably Epic Live"));
                assert!(!message.contains("http") && !message.contains(".com"));
                assert!(details.contains("Pre-flight spec guard"));
            }
            other => panic!("expected SimMsg::Failed, got {other:?}"),
        }
    }

    #[test]
    fn sim_thread_waits_for_in_flight_catalog_load_and_reloads_on_mtime_change() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_catalog_load_or_wait_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let rb_dir = base.join("shared").join("raidbots");
        fs::create_dir_all(&rb_dir).unwrap();
        fs::write(
            rb_dir.join("rb_instances.json"),
            r#"[{"id":2001,"name":"Test Raid","type":"raid","encounters":[{"id":3001,"name":"Boss"}]}]"#,
        )
        .unwrap();
        fs::write(
            rb_dir.join("rb_equippable-items.json"),
            r#"[{"id":249806,"name":"Radiant Plume","itemClass":4,"itemSubClass":0,"inventoryType":12,"uniqueEquipped":true,"itemLimit":{"category":704,"quantity":1},"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]}]"#,
        )
        .unwrap();

        let reload = ReloadHandle::new_for_test();
        // Simulate model loader actively parsing the 53 MB catalog.
        reload.set_loading_for_test(true, None, None);

        let r_bg = reload.clone();
        let rb_bg = rb_dir.clone();
        let loader_thread = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(80));
            let cat = Arc::new(RaidbotsCatalog::from_dir(&rb_bg).unwrap());
            let inst_m = fs::metadata(rb_bg.join("rb_instances.json")).unwrap();
            let eq_m = fs::metadata(rb_bg.join("rb_equippable-items.json")).unwrap();
            let stamp = (
                Some((inst_m.modified().unwrap_or(UNIX_EPOCH), inst_m.len())),
                (eq_m.modified().unwrap_or(UNIX_EPOCH), eq_m.len()),
            );
            r_bg.set_loading_for_test(false, Some(stamp), Some(cat));
        });

        let state = Mutex::new(RunnerChildState::default());
        let parsed = parse_simc_text(SAMPLE_ROGUE).unwrap();
        let req = SimRequest {
            simc_bin: PathBuf::from("unused"),
            root: base.clone(),
            parsed,
            sim_type: SimType::TopGear,
            drop_ilvl: None,
            loot_spec_override: None,
            stages: vec![Tag::T1],
            catalog: None,
            reload: Some(reload.clone()),
        };

        // Top Gear sim thread waits for the in-flight catalog load and gets the exact shared Arc!
        let resolved1 = match resolve_catalog_for_sim(&req, &state) {
            CatalogResolve::Ready(Some(cat)) => cat,
            other => panic!(
                "expected Ready(Some), got {}",
                matches!(other, CatalogResolve::Ready(None))
            ),
        };
        loader_thread.join().unwrap();
        let from_handle = reload.raidbots_catalog().unwrap();
        assert!(
            Arc::ptr_eq(&resolved1, &from_handle),
            "load-or-wait must reuse the exact Arc published by the loader"
        );
        assert!(resolved1.item_meta(249806).unwrap().unique_equipped);

        // Modifying rb_equippable-items.json invalidates the stamp and triggers a fresh load!
        fs::write(
            rb_dir.join("rb_equippable-items.json"),
            r#"[{"id":249806,"name":"Radiant Plume Updated","itemClass":4,"itemSubClass":0,"inventoryType":12,"uniqueEquipped":false,"stats":[{"id":3}],"sources":[{"instanceId":2001,"encounterId":3001}]}]"#,
        )
        .unwrap();
        let resolved2 = match resolve_catalog_for_sim(&req, &state) {
            CatalogResolve::Ready(Some(cat)) => cat,
            _ => panic!("expected reloaded catalog"),
        };
        assert!(!Arc::ptr_eq(&resolved1, &resolved2));
        assert!(!resolved2.item_meta(249806).unwrap().unique_equipped);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn b1_run_local_sim_fails_cleanly_on_missing_bin_nonzero_exit_empty_json_and_truncated_json() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_b1_sim_runner_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("root");
        let bins = base.join("bins");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&bins).unwrap();

        let parsed = parse_simc_text(SAMPLE_ROGUE).unwrap();

        let run_and_wait = |simc_bin: PathBuf| -> SimMsg {
            let req = SimRequest {
                simc_bin,
                root: root.clone(),
                parsed: parsed.clone(),
                sim_type: SimType::QuickSim,
                drop_ilvl: None,
                loot_spec_override: None,
                stages: vec![Tag::T1],
                catalog: None,
                reload: None,
            };
            let handle = start_local_sim(req, || {});
            loop {
                match handle
                    .rx
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap()
                {
                    SimMsg::Progress { .. } => continue,
                    terminal => return terminal,
                }
            }
        };

        assert!(matches!(
            run_and_wait(bins.join("missing_simc.exe")),
            SimMsg::Failed { .. }
        ));

        #[cfg(windows)]
        {
            let nz = bins.join("nonzero.cmd");
            fs::write(&nz, "@echo off\r\necho boom 1>&2\r\nexit /b 40\r\n").unwrap();
            assert!(matches!(run_and_wait(nz), SimMsg::Failed { .. }));

            let empty_json = bins.join("empty_json.cmd");
            fs::write(
                &empty_json,
                "@echo off\r\nfor %%A in (%*) do (\r\n  set \"arg=%%~A\"\r\n  setlocal enabledelayedexpansion\r\n  if \"!arg:~0,6!\"==\"json2=\" (\r\n    type nul > \"!arg:~6!\"\r\n  )\r\n  endlocal\r\n)\r\nexit /b 0\r\n",
            )
            .unwrap();
            assert!(matches!(run_and_wait(empty_json), SimMsg::Failed { .. }));

            let trunc_json = bins.join("trunc_json.cmd");
            fs::write(
                &trunc_json,
                "@echo off\r\nfor %%A in (%*) do (\r\n  set \"arg=%%~A\"\r\n  setlocal enabledelayedexpansion\r\n  if \"!arg:~0,6!\"==\"json2=\" (\r\n    echo {\"sim\":{\"players\":[ > \"!arg:~6!\"\r\n  )\r\n  endlocal\r\n)\r\nexit /b 0\r\n",
            )
            .unwrap();
            assert!(matches!(run_and_wait(trunc_json), SimMsg::Failed { .. }));
        }

        assert!(engine::runs::discover(&root).is_empty());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn b1_bounded_log_ring_caps_memory_and_repeated_runs_produce_unique_ids() {
        let mut ring = VecDeque::new();
        for i in 0..1000 {
            push_bounded_log_line(&mut ring, format!("line-{i}-{}", "x".repeat(5000)));
        }
        assert_eq!(ring.len(), MAX_STAGE_LOG_LINES);
        assert!(ring.front().unwrap().starts_with("line-744-"));
        assert!(ring.back().unwrap().starts_with("line-999-"));
        assert!(ring.iter().all(|l| l.len() <= MAX_STAGE_LOG_LINE_BYTES + 4));

        let mut ids = HashSet::new();
        for _ in 0..50 {
            assert!(ids.insert(generate_run_id(SimType::TopGear)));
        }
    }

    #[test]
    fn f4b_run_single_stage_cancel_does_not_block_on_grandchild_open_pipe() {
        let (simc_bin, args): (&Path, Vec<String>) = if cfg!(windows) {
            (
                Path::new("cmd"),
                vec![
                    "/C".into(),
                    "start /B ping -n 6 127.0.0.1 & ping -n 6 127.0.0.1".into(),
                ],
            )
        } else {
            (
                Path::new("sh"),
                vec!["-c".into(), "sleep 5 & sleep 5".into()],
            )
        };

        let state = Arc::new(Mutex::new(RunnerChildState::default()));
        let cancel_state = state.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(250));
            cancel_and_reap(&cancel_state);
        });

        let (tx, _rx) = channel();
        let mut log_lines = Vec::new();
        let t0 = Instant::now();
        let outcome = run_single_stage(
            simc_bin,
            &args,
            1,
            1,
            "1 Target",
            t0,
            &state,
            &mut log_lines,
            &tx,
            &|| {},
        );
        let elapsed = t0.elapsed();
        assert!(matches!(outcome, StageRunOutcome::Cancelled));
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "cancelled run_single_stage blocked on inherited pipe handles for {elapsed:?}"
        );
    }

    #[test]
    fn f4c_top_gear_pass2_merge_failure_leaves_pass1_stage1_unmodified() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_f4c_pass2_merge_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let pass1_t1_json = r#"{"version":"1210-01","sim":{"options":{"fight_style":"Patchwerk","desired_targets":1},"players":[{"name":"Nem","specialization":"Subtlety Rogue","collected_data":{"dps":{"mean":100000.0,"mean_std_dev":50.0}}}],"profilesets":{"results":[{"name":"bag_head_0","mean":101000.0,"mean_std_dev":50.0}]}}}"#;
        let pass1_t5_json = r#"{"version":"1210-01","sim":{"options":{"fight_style":"Patchwerk","desired_targets":5},"players":[{"name":"Nem","specialization":"Subtlety Rogue","collected_data":{"dps":{"mean":300000.0,"mean_std_dev":80.0}}}],"profilesets":{"results":[{"name":"bag_head_0","mean":303000.0,"mean_std_dev":80.0}]}}}"#;
        let combo_t1_json = r#"{"version":"1210-01","sim":{"profilesets":{"results":[{"name":"combo_1_head_chest","mean":104000.0,"mean_std_dev":50.0}]}}}"#;
        let corrupt_combo_t5 = "{ truncated pass2 json";

        let p1_t1 = base.join("run_1t.json");
        let p1_t5 = base.join("run_5t.json");
        let c2_t1 = base.join("run_combo_1t.json");
        let c2_t5 = base.join("run_combo_5t.json");
        fs::write(&p1_t1, pass1_t1_json).unwrap();
        fs::write(&p1_t5, pass1_t5_json).unwrap();
        fs::write(&c2_t1, combo_t1_json).unwrap();
        fs::write(&c2_t5, corrupt_combo_t5).unwrap();

        let mut staged = BTreeMap::new();
        staged.insert(Tag::T1, p1_t1.clone());
        staged.insert(Tag::T5, p1_t5.clone());
        let mut combos = BTreeMap::new();
        combos.insert(Tag::T1, c2_t1.clone());
        combos.insert(Tag::T5, c2_t5.clone());

        let ok = merge_pass2_staged_outputs(&base, "run", &mut staged, &combos);
        assert!(!ok);
        assert_eq!(staged.get(&Tag::T1), Some(&p1_t1));
        assert_eq!(fs::read_to_string(&p1_t1).unwrap(), pass1_t1_json);
        assert_eq!(fs::read_to_string(&p1_t5).unwrap(), pass1_t5_json);

        let combo_t5_json = r#"{"version":"1210-01","sim":{"profilesets":{"results":[{"name":"combo_1_head_chest","mean":310000.0,"mean_std_dev":80.0}]}}}"#;
        fs::write(&c2_t5, combo_t5_json).unwrap();
        let ok2 = merge_pass2_staged_outputs(&base, "run", &mut staged, &combos);
        assert!(ok2);
        let merged_t1 = fs::read_to_string(staged.get(&Tag::T1).unwrap()).unwrap();
        assert!(merged_t1.contains("combo_1_head_chest"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn p1_1_cancel_commit_guard_merge_cancel_rollback_and_join_if_committing() {
        use std::sync::atomic::AtomicBool;

        let state = Mutex::new(RunnerChildState::default());
        cancel_and_reap(&state);
        assert!(try_begin_commit(&state).is_none());

        let state2 = Mutex::new(RunnerChildState::default());
        {
            let _guard = try_begin_commit(&state2).expect("commit allowed when not cancelled");
            assert!(state2.lock().unwrap().committing);
        }
        assert!(!state2.lock().unwrap().committing);

        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_p1_1_cancel_rollback_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let sims_dir = base.join("sims");
        let out_dir = sims_dir.join("out");
        let stage_dir = sims_dir.join(".run-stage-test");
        fs::create_dir_all(&out_dir).unwrap();
        fs::create_dir_all(&stage_dir).unwrap();

        let p1_json = r#"{"version":"1210-01","sim":{"options":{"fight_style":"Patchwerk","desired_targets":1},"players":[{"name":"Nem","specialization":"Subtlety Rogue","collected_data":{"dps":{"mean":100000.0,"mean_std_dev":50.0}}}],"profilesets":{"results":[{"name":"bag_head_0","mean":101000.0,"mean_std_dev":50.0}]}}}"#;
        let c2_json = r#"{"version":"1210-01","sim":{"profilesets":{"results":[{"name":"combo_1","mean":104000.0,"mean_std_dev":50.0}]}}}"#;
        let p1_t1 = stage_dir.join("run_1t.json");
        let p1_t5 = stage_dir.join("run_5t.json");
        let c2_t1 = stage_dir.join("run_combo_1t.json");
        let c2_t5 = stage_dir.join("run_combo_5t.json");
        fs::write(&p1_t1, p1_json).unwrap();
        fs::write(&p1_t5, p1_json).unwrap();
        fs::write(&c2_t1, c2_json).unwrap();
        fs::write(&c2_t5, c2_json).unwrap();

        let mut staged = BTreeMap::new();
        staged.insert(Tag::T1, p1_t1.clone());
        staged.insert(Tag::T5, p1_t5.clone());
        let mut combos = BTreeMap::new();
        combos.insert(Tag::T1, c2_t1);
        combos.insert(Tag::T5, c2_t5);

        let calls = std::sync::atomic::AtomicUsize::new(0);
        let res =
            merge_pass2_staged_outputs_cancellable(&stage_dir, "run", &mut staged, &combos, || {
                calls.fetch_add(1, Ordering::Relaxed) >= 2
            });
        assert_eq!(res, Pass2MergeResult::Cancelled);
        assert_eq!(staged.get(&Tag::T1), Some(&p1_t1));

        let mut pub_staged = BTreeMap::new();
        pub_staged.insert(Tag::T1, p1_t1.clone());
        pub_staged.insert(Tag::T5, stage_dir.join("missing_stage_5t.json"));
        let meta = vec![GeneratedMetaEntry {
            name: "bag_head_0".into(),
            slot: "head".into(),
            kind: "owned".into(),
            id: 100,
            item: "Helm".into(),
            source: "Owned".into(),
            boss: String::new(),
            owned: true,
            ilvl: Some(334),
        }];
        let err = publish_sim_run(
            &sims_dir,
            &out_dir,
            "rollback_run",
            "rogue=\"Nem\"\n",
            &meta,
            &pub_staged,
        );
        assert!(err.is_err());
        assert!(!sims_dir.join("rollback_run.simc").exists());
        assert!(!sims_dir.join("rollback_run_meta.json").exists());
        assert!(!out_dir.join("rollback_run_1t.json").exists());
        assert!(!out_dir.join("rollback_run_5t.json").exists());

        let finished = Arc::new(AtomicBool::new(false));
        let finished_w = finished.clone();
        let st = Arc::new(Mutex::new(RunnerChildState {
            cancelled: false,
            committing: true,
            child: None,
            #[cfg(windows)]
            job: None,
        }));
        let st_w = st.clone();
        let (_tx, rx) = channel();
        let worker = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(60));
            finished_w.store(true, Ordering::Release);
            st_w.lock().unwrap().committing = false;
        });
        let mut handle = SimJobHandle::from_parts_for_test(rx, st, Some(worker));
        handle.cancel();
        handle.join_if_committing();
        assert!(finished.load(Ordering::Acquire));
        drop(handle);
        assert!(stage_dir.is_dir());

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    #[test]
    fn p1_8_windows_job_object_kills_assigned_child_on_close() {
        #[cfg(target_pointer_width = "64")]
        assert_eq!(
            std::mem::size_of::<win_job::JobObjectExtendedLimitInformation>(),
            144
        );
        #[cfg(target_pointer_width = "32")]
        assert_eq!(
            std::mem::size_of::<win_job::JobObjectExtendedLimitInformation>(),
            112
        );

        let job = win_job::WinJobObject::new_kill_on_close().expect("create Windows Job Object");
        let mut child = Command::new("cmd")
            .args(["/C", "ping -n 10 127.0.0.1 > nul"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleeper child");
        assert!(job.assign_child(&child));

        drop(job);
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        let mut exited = false;
        while Instant::now() < deadline {
            if child.try_wait().unwrap().is_some() {
                exited = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        if !exited {
            let _ = child.kill();
        }
        let _ = child.wait();
        assert!(exited);
    }

    #[test]
    fn p1_11_cr_splitting_and_incremental_raw_byte_cap() {
        let cr_stream: &[u8] = b"Simulating 10%\rSimulating 20%\rDone\r\nNext line\n";
        let mut lines = Vec::new();
        drain_lossy_lines(cr_stream, |l| lines.push(l));
        assert_eq!(
            lines,
            vec!["Simulating 10%", "Simulating 20%", "Done", "Next line"]
        );

        let mut huge = vec![b'X'; MAX_STAGE_LOG_LINE_BYTES + 200_000];
        huge.extend_from_slice(b"\nafter_huge");
        let mut capped = Vec::new();
        drain_lossy_lines(huge.as_slice(), |l| capped.push(l));
        assert_eq!(capped.len(), 2);
        assert!(capped[0].ends_with('…'));
        assert_eq!(capped[0].len(), MAX_STAGE_LOG_LINE_BYTES + '…'.len_utf8());
        assert_eq!(capped[1], "after_huge");
    }

    #[test]
    fn p1_12_failed_top_gear_pass2_emits_completed_with_structured_warning() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_p1_12_pass2_warn_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let simc_text = r#"
rogue="Pass2Test"
level=90
spec=subtlety
head=,id=100001,ilevel=330
chest=,id=100002,ilevel=330
### Gear from Bags
# Bag Helm (341)
# head=,id=200001,ilevel=341
# Bag Chest (341)
# chest=,id=200002,ilevel=341
"#;
        let parsed = parse_simc_text(simc_text).unwrap();

        #[cfg(windows)]
        let fake_simc = {
            let p = base.join("fake_simc.cmd");
            let script = r#"@echo off
setlocal enabledelayedexpansion
set "INPUT=%~1"
set "JSONOUT="
for %%A in (%*) do (
  set "ARG=%%~A"
  if "!ARG:~0,6!"=="json2=" set "JSONOUT=!ARG:~6!"
)
echo !INPUT! | findstr /I "_combos.simc" >nul
if not errorlevel 1 (
  echo SIMC_PASS2_BOOM_ERROR
  exit /b 42
)
> "!JSONOUT!" echo {"version":"1210-01","sim":{"options":{"fight_style":"Patchwerk","desired_targets":1},"players":[{"name":"Pass2Test","specialization":"Subtlety Rogue","collected_data":{"dps":{"mean":100000.0,"mean_std_dev":50.0}}}],"profilesets":{"results":[{"name":"bag_head_0_Bag_Helm","mean":105000.0,"mean_std_dev":50.0},{"name":"bag_chest_1_Bag_Chest","mean":104000.0,"mean_std_dev":50.0}]}}}
exit /b 0
"#;
            fs::write(&p, script).unwrap();
            p
        };
        #[cfg(not(windows))]
        let fake_simc = {
            use std::os::unix::fs::PermissionsExt;
            let p = base.join("fake_simc.sh");
            let script = r#"#!/bin/sh
INPUT="$1"
JSONOUT=""
for arg in "$@"; do
  case "$arg" in
    json2=*) JSONOUT="${arg#json2=}" ;;
  esac
done
case "$INPUT" in
  *_combos.simc)
    echo "SIMC_PASS2_BOOM_ERROR"
    exit 42
    ;;
esac
cat > "$JSONOUT" <<'EOF'
{"version":"1210-01","sim":{"options":{"fight_style":"Patchwerk","desired_targets":1},"players":[{"name":"Pass2Test","specialization":"Subtlety Rogue","collected_data":{"dps":{"mean":100000.0,"mean_std_dev":50.0}}}],"profilesets":{"results":[{"name":"bag_head_0_Bag_Helm","mean":105000.0,"mean_std_dev":50.0},{"name":"bag_chest_1_Bag_Chest","mean":104000.0,"mean_std_dev":50.0}]}}}
EOF
exit 0
"#;
            fs::write(&p, script).unwrap();
            let mut perms = fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&p, perms).unwrap();
            p
        };

        let (tx, rx) = channel();
        let state = Arc::new(Mutex::new(RunnerChildState::default()));
        run_local_sim(
            SimRequest {
                simc_bin: fake_simc,
                root: base.clone(),
                parsed,
                sim_type: SimType::TopGear,
                drop_ilvl: None,
                loot_spec_override: None,
                stages: vec![Tag::T1],
                catalog: None,
                reload: None,
            },
            &state,
            &tx,
            &|| {},
        );

        let mut completed = None;
        while let Ok(msg) = rx.try_recv() {
            if let SimMsg::Completed {
                char_key,
                run_id,
                player,
                warning,
            } = msg
            {
                completed = Some((char_key, run_id, player, warning));
            }
        }
        let (_, run_id, player, warning) =
            completed.expect("Pass 1 fallback must still emit SimMsg::Completed");
        assert_eq!(player, "Pass2Test");
        let warn = warning.expect("Failed Top Gear Pass 2 must attach a structured warning");
        assert!(warn.summary.contains("Pass 2"));
        assert!(
            warn.log_tail
                .iter()
                .any(|l| l.contains("SIMC_PASS2_BOOM_ERROR") || l.contains("exited"))
        );
        assert!(
            base.join("rogue")
                .join("subtlety_pass2test")
                .join("sims")
                .join("out")
                .join(format!("{run_id}_1t.json"))
                .is_file()
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn f2_top_gear_enforces_max1_trinket_limit_when_rb_instances_missing_or_corrupt() {
        let simc_text = "\
rogue=\"PlumeGuard\"
level=80
race=night_elf
role=attack
spec=subtlety
talents=CUQAAAAAAAAAAAAAAAAAAAAAAAAM2mBAAAAAgZZMWmGzwMGzYmxwMmZmZmx2YmxMzMzMjxsNMzAAAAAWMLmZGMzMbA

trinket1=,id=250218,ilevel=334
trinket2=,id=250220,ilevel=334

# Radiant Plume (334)
# trinket1=,id=250219,ilevel=334
";
        let parsed = parse_simc_text(simc_text).unwrap();
        let equippable_json = r#"[
            {"id":250218,"name":"Plume A","itemClass":4,"itemSubClass":0,"inventoryType":12,"itemLimit":{"category":704,"quantity":1}},
            {"id":250219,"name":"Plume B","itemClass":4,"itemSubClass":0,"inventoryType":12,"itemLimit":{"category":704,"quantity":1}},
            {"id":250220,"name":"Other Trinket","itemClass":4,"itemSubClass":0,"inventoryType":12}
        ]"#;

        for (case_name, inst_payload) in [
            ("missing", None),
            ("corrupt", Some(b"{ not valid json" as &[u8])),
        ] {
            let base = std::env::temp_dir().join(format!(
                "nem_sim_coach_f2_topgear_resilient_{case_name}_{}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&base);
            let rb_dir = base.join("shared").join("raidbots");
            fs::create_dir_all(&rb_dir).unwrap();
            fs::write(rb_dir.join("rb_equippable-items.json"), equippable_json).unwrap();
            if let Some(bad_inst) = inst_payload {
                fs::write(rb_dir.join("rb_instances.json"), bad_inst).unwrap();
            }

            let state = Mutex::new(RunnerChildState::default());
            for with_reload in [false, true] {
                let reload = with_reload.then(ReloadHandle::new_for_test);
                let tg_req = SimRequest {
                    simc_bin: PathBuf::from("simc"),
                    root: base.clone(),
                    parsed: parsed.clone(),
                    sim_type: SimType::TopGear,
                    drop_ilvl: None,
                    loot_spec_override: None,
                    stages: vec![Tag::T1],
                    catalog: None,
                    reload: reload.clone(),
                };
                let cat = match resolve_catalog_for_sim(&tg_req, &state) {
                    CatalogResolve::Ready(Some(cat)) => cat,
                    other => panic!(
                        "Top Gear must load rb_equippable-items.json metadata when rb_instances.json is {case_name} (with_reload={with_reload}), got {}",
                        match other {
                            CatalogResolve::Ready(None) => "Ready(None)",
                            CatalogResolve::Cancelled => "Cancelled",
                            CatalogResolve::Failed(_) => "Failed",
                            CatalogResolve::Ready(Some(_)) => unreachable!(),
                        }
                    ),
                };
                assert!(
                    cat.item_meta(250218)
                        .and_then(|m| m.item_limit)
                        .is_some_and(|l| l.category == 704 && l.quantity == 1)
                );

                // Top Gear profile generation must block putting Plume B in trinket2 alongside
                // Plume A in trinket1 (same max-1 category 704), while still allowing Plume B
                // to replace Plume A in trinket1.
                let profile = generate_simc_input_with_meta(
                    &parsed,
                    SimType::TopGear,
                    None,
                    cat.item_meta_map(),
                    None,
                )
                .unwrap();
                assert!(
                    !profile.simc_body.contains("trinket2=,id=250219"),
                    "Top Gear must block illegal max-1 category-704 trinket pairing when rb_instances.json is {case_name}"
                );
                assert!(
                    profile.simc_body.contains("trinket1=,id=250219"),
                    "Top Gear must still allow replacing Plume A in trinket1 with Plume B"
                );

                // Droptimizer must fail cleanly noting missing/corrupt instances.
                let drop_req = SimRequest {
                    simc_bin: PathBuf::from("simc"),
                    root: base.clone(),
                    parsed: parsed.clone(),
                    sim_type: SimType::Droptimizer,
                    drop_ilvl: Some(334),
                    loot_spec_override: None,
                    stages: vec![Tag::T1],
                    catalog: None,
                    reload,
                };
                assert!(
                    matches!(
                        resolve_catalog_for_sim(&drop_req, &state),
                        CatalogResolve::Failed(ref msg) if msg.contains("instance")
                    ),
                    "Droptimizer must report missing/corrupt rb_instances.json cleanly for case {case_name}"
                );
            }

            let _ = fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn wp_f8_isolated_weekly_plan_publish_is_unseen_by_runs_discover_and_emits_dedicated_msg() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_wp_f8_isolated_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let simc = r#"
rogue="Nemreaper"
level=90
spec=subtlety
head=,id=101,ilevel=321

### Weekly Reward Choices
# Uncached Vault Ring (334)
# finger1=,id=999001,ilevel=334
### End of Weekly Reward Choices
"#;
        let parsed = parse_simc_text(simc).unwrap();
        let char_key = format!(
            "{}/{}",
            parsed.class_slug().unwrap(),
            parsed.char_slug().unwrap()
        );

        let (tx, rx) = channel();
        let state = Arc::new(Mutex::new(RunnerChildState::default()));
        // Catalog is empty -> Vault choice 999001 fails closed into skipped_choices, publishes
        // directly to <app_data>/WeeklyPlan/<char_key>/Vault/result.json without spawning simc.
        run_weekly_plan_sim(
            WeeklyPlanSimRequest {
                simc_bin: PathBuf::from("unused_when_all_skipped"),
                root: base.clone(),
                app_data: base.clone(),
                parsed,
                char_key: char_key.clone(),
                kind: WeeklyPlanSimKind::Vault,
                focus: Focus::MPlus,
                loot_spec: Some("subtlety".into()),
                simc_version: Some("1210-01".into()),
                vault_items: vec![
                    engine::simc_profile::parse_vault_text(
                        "# Uncached Vault Ring (334)\n# finger1=,id=999001,ilevel=334\n",
                    )
                    .pop()
                    .unwrap(),
                ],
                upgrade_catalog: None,
                catalog: None,
                reload: None,
            },
            &state,
            &tx,
            &|| {},
        );

        let msg = rx.try_recv().expect("expected WeeklyPlanCompleted");
        match msg {
            SimMsg::WeeklyPlanCompleted {
                kind,
                char_key: got_key,
                result,
            } => {
                assert_eq!(kind, WeeklyPlanSimKind::Vault);
                assert_eq!(got_key, char_key);
                assert!(result.entries.is_empty());
                assert_eq!(result.skipped_choices.len(), 1);
                assert_eq!(result.skipped_choices[0].item_id, 999001);
            }
            other => panic!("expected SimMsg::WeeklyPlanCompleted, got {other:?}"),
        }

        // Verify exact capitalized isolated path (House Rule 7: WeeklyPlan/<char>/Vault/result.json)
        let expected_file = base
            .join("WeeklyPlan")
            .join("rogue")
            .join("subtlety_nemreaper")
            .join("Vault")
            .join("result.json");
        assert!(expected_file.is_file());

        // Verify runs::discover completely ignores WeeklyPlan artifacts (even when app_data == root).
        assert!(engine::runs::discover(&base).is_empty());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn f3_dn2_droptimizer_loot_spec_override_changes_candidates_and_emits_loot_spec_header() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_f3_dn2_loot_spec_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let insts = br#"[
            {"id":-1,"name":"Mythic+ Dungeons","type":"mplus-chest","encounters":[
                {"id":1030,"name":"Temple of Sethraliss"}
            ]}
        ]"#;
        let items = br#"[
            {"id":600001,"name":"Outlaw Cutlass","itemClass":2,"itemSubClass":7,"inventoryType":13,"stats":[{"id":3}],"sources":[{"instanceId":-1,"encounterId":1030}]},
            {"id":600002,"name":"Outlaw Trinket","itemClass":4,"itemSubClass":0,"inventoryType":12,"specs":[260],"stats":[{"id":3}],"sources":[{"instanceId":-1,"encounterId":1030}]},
            {"id":600003,"name":"Subtlety Only Trinket","itemClass":4,"itemSubClass":0,"inventoryType":12,"specs":[261],"stats":[{"id":3}],"sources":[{"instanceId":-1,"encounterId":1030}]}
        ]"#;
        let catalog = Arc::new(RaidbotsCatalog::from_bytes(insts, items).unwrap());
        let parsed = parse_simc_text(
            "rogue=\"LootSpecTest\"\nlevel=90\nspec=subtlety\nhead=,id=101,ilevel=321\nmain_hand=,id=102,ilevel=321\noff_hand=,id=103,ilevel=321\n",
        )
        .unwrap();

        // Cross-platform fake simc that writes a valid minimal JSON2 file to the json2=<path> arg.
        let fake_simc = {
            #[cfg(windows)]
            {
                let p = base.join("fake_simc_dn2.cmd");
                let script = concat!(
                    "@echo off\r\n",
                    "setlocal enabledelayedexpansion\r\n",
                    "set OUT=\r\n",
                    "for %%A in (%*) do (\r\n",
                    "  set ARG=%%~A\r\n",
                    "  if \"!ARG:~0,6!\"==\"json2=\" set OUT=!ARG:~6!\r\n",
                    ")\r\n",
                    "if not defined OUT exit /b 2\r\n",
                    "> \"!OUT!\" echo {\"version\":\"1210-01\",\"sim\":{\"options\":{\"fight_style\":\"Patchwerk\",\"desired_targets\":1},\"players\":[{\"name\":\"LootSpecTest\",\"specialization\":\"Subtlety Rogue\",\"collected_data\":{\"dps\":{\"mean\":100000.0,\"mean_std_dev\":50.0}}}],\"profilesets\":{\"results\":[]}}}\r\n",
                    "exit /b 0\r\n"
                );
                fs::write(&p, script).unwrap();
                p
            }
            #[cfg(not(windows))]
            {
                use std::os::unix::fs::PermissionsExt;
                let p = base.join("fake_simc_dn2.sh");
                let script = "#!/bin/sh\nout=''\nfor a in \"$@\"; do\n  case \"$a\" in\n    json2=*) out=\"${a#json2=}\" ;;\n  esac\ndone\nprintf '%s' '{\"version\":\"1210-01\",\"sim\":{\"options\":{\"fight_style\":\"Patchwerk\",\"desired_targets\":1},\"players\":[{\"name\":\"LootSpecTest\",\"specialization\":\"Subtlety Rogue\",\"collected_data\":{\"dps\":{\"mean\":100000.0,\"mean_std_dev\":50.0}}}],\"profilesets\":{\"results\":[]}}}' > \"$out\"\nexit 0\n";
                fs::write(&p, script).unwrap();
                let mut perms = fs::metadata(&p).unwrap().permissions();
                perms.set_mode(0o755);
                fs::set_permissions(&p, perms).unwrap();
                p
            }
        };

        let (tx, rx) = channel();
        let state = Arc::new(Mutex::new(RunnerChildState::default()));
        run_local_sim(
            SimRequest {
                simc_bin: fake_simc,
                root: base.clone(),
                parsed,
                sim_type: SimType::Droptimizer,
                drop_ilvl: Some(334),
                loot_spec_override: Some("outlaw".into()),
                stages: vec![Tag::T1],
                catalog: Some(catalog),
                reload: None,
            },
            &state,
            &tx,
            &|| {},
        );

        let mut completed_run_id = None;
        while let Ok(msg) = rx.try_recv() {
            if let SimMsg::Completed { run_id, .. } = msg {
                completed_run_id = Some(run_id);
            }
        }
        let run_id = completed_run_id.expect("Droptimizer with loot_spec_override must succeed");
        let simc_path = base
            .join("rogue")
            .join("subtlety_lootspectest")
            .join("sims")
            .join(format!("{run_id}.simc"));
        let simc_text = fs::read_to_string(&simc_path).unwrap();

        // DN2 proofs:
        // 1. Overridden loot_spec is recorded in the published .simc header.
        assert!(
            simc_text.contains("# loot_spec=outlaw"),
            "published Droptimizer .simc must emit # loot_spec=outlaw:\n{simc_text}"
        );
        // 2. Outlaw-only 1H sword (600001) and Outlaw trinket (600002) ARE included.
        assert!(
            simc_text.contains("id=600001"),
            "Outlaw loot_spec_override must include Outlaw 1H sword"
        );
        assert!(
            simc_text.contains("id=600002"),
            "Outlaw loot_spec_override must include Outlaw trinket"
        );
        // 3. Subtlety-only trinket (600003) is EXCLUDED under Outlaw override.
        assert!(
            !simc_text.contains("id=600003"),
            "Outlaw loot_spec_override must exclude Subtlety-only trinket"
        );

        let _ = fs::remove_dir_all(&base);
    }
}
