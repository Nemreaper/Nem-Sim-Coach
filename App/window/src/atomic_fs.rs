//! Crash-safe atomic filesystem primitives: atomic file replacement, collision-safe temp writes,
//! RAII staging directories, transactional backup-and-restore batch commit, stale staging sweeper,
//! and UTC `YYYY-MM-DD` file-time formatting.
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Formats a `SystemTime` as UTC `YYYY-MM-DD` (e.g. `2026-12-06`).
pub fn ymd(t: SystemTime) -> String {
    let secs = t
        .duration_since(UNIX_EPOCH)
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

fn next_unique_suffix() -> (u128, u64) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    (nanos, seq)
}

/// RAII temporary directory (`<parent>/.<prefix>-<pid>-<nanos>-<seq>`) that always cleans itself
/// up on `Drop`.
pub struct StagingDir {
    path: PathBuf,
}

impl StagingDir {
    pub fn create(parent: &Path, prefix: &str) -> Result<Self, String> {
        fs::create_dir_all(parent).map_err(|e| format!("create parent dir: {e}"))?;
        let (nanos, seq) = next_unique_suffix();
        let path = parent.join(format!(".{prefix}-{}-{nanos}-{seq:x}", std::process::id()));
        fs::create_dir_all(&path).map_err(|e| format!("create staging dir: {e}"))?;
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Atomically replaces `dst` with `src` (both must reside on the same volume/directory).
pub fn atomic_replace_file(src: &Path, dst: &Path) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create target parent: {e}"))?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
        // SAFETY: Standard Win32 `kernel32` `MoveFileExW` ABI (null-terminated UTF-16 path
        // pointers and bitmask flags).
        unsafe extern "system" {
            fn MoveFileExW(
                lp_existing_file_name: *const u16,
                lp_new_file_name: *const u16,
                dw_flags: u32,
            ) -> i32;
        }
        let mut src_w: Vec<u16> = src.as_os_str().encode_wide().collect();
        src_w.push(0);
        let mut dst_w: Vec<u16> = dst.as_os_str().encode_wide().collect();
        dst_w.push(0);
        let mut last_err: Option<io::Error> = None;
        for attempt in 0..4u32 {
            // SAFETY: Both pointers are valid null-terminated UTF-16 strings for the call duration.
            let ok = unsafe {
                MoveFileExW(
                    src_w.as_ptr(),
                    dst_w.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            };
            if ok != 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            let transient = matches!(err.raw_os_error(), Some(5 | 32));
            last_err = Some(err);
            if !transient || attempt == 3 {
                break;
            }
            std::thread::sleep(Duration::from_millis(15 * (1u64 << attempt)));
        }
        Err(format!(
            "atomic replace failed: {}",
            last_err.unwrap_or_else(|| io::Error::other("unknown error"))
        ))
    }
    #[cfg(not(windows))]
    {
        fs::rename(src, dst).map_err(|e| format!("atomic replace failed: {e}"))
    }
}

/// Writes to a collision-safe sibling temp file using `write_fn`, fsyncs, and atomically replaces
/// `dst`. On any write or replace error, removes the temp file and leaves any existing `dst`
/// untouched.
pub fn write_atomic_with<F>(dst: &Path, write_fn: F) -> Result<(), String>
where
    F: FnOnce(&mut File) -> io::Result<()>,
{
    let parent = dst
        .parent()
        .ok_or_else(|| "target path has no parent".to_string())?;
    fs::create_dir_all(parent).map_err(|e| format!("create dir: {e}"))?;
    let (nanos, seq) = next_unique_suffix();
    let tmp = parent.join(format!(
        ".{}.tmp-{}-{nanos}-{seq:x}",
        dst.file_name().and_then(|s| s.to_str()).unwrap_or("file"),
        std::process::id()
    ));
    let write_res = (|| -> io::Result<()> {
        let mut f = File::create(&tmp)?;
        write_fn(&mut f)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("write temp file: {e}"));
    }
    if let Err(e) = atomic_replace_file(&tmp, dst) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Writes `bytes` to a sibling temp file and atomically replaces `dst`.
pub fn write_atomic_bytes(dst: &Path, bytes: &[u8]) -> Result<(), String> {
    write_atomic_with(dst, |f| f.write_all(bytes))
}

/// One file operation inside a transactional [`commit_batch`].
#[derive(Clone, Debug)]
pub enum BatchOp {
    /// Atomically writes `bytes` to `dst`.
    WriteBytes { dst: PathBuf, bytes: Vec<u8> },
    /// Atomically replaces `dst` with already-staged file `src`.
    ReplaceFile { src: PathBuf, dst: PathBuf },
}

impl BatchOp {
    fn dst(&self) -> &Path {
        match self {
            BatchOp::WriteBytes { dst, .. } | BatchOp::ReplaceFile { dst, .. } => dst,
        }
    }
}

/// Creates a sibling backup of an existing regular file `dst` using O(1) hard-link when supported,
/// falling back to `fs::copy` on filesystems without hard links.
fn backup_existing_file(dst: &Path) -> Result<Option<PathBuf>, String> {
    if !dst.is_file() {
        return Ok(None);
    }
    let parent = dst
        .parent()
        .ok_or_else(|| format!("target path {} has no parent", dst.display()))?;
    let (nanos, seq) = next_unique_suffix();
    let bak = parent.join(format!(
        ".{}.bak-{}-{nanos}-{seq:x}",
        dst.file_name().and_then(|s| s.to_str()).unwrap_or("file"),
        std::process::id()
    ));
    if fs::hard_link(dst, &bak).is_err() {
        fs::copy(dst, &bak).map_err(|e| format!("backup {}: {e}", dst.display()))?;
    }
    Ok(Some(bak))
}

fn rollback_applied(applied: &[(PathBuf, Option<PathBuf>)]) {
    for (dst, bak) in applied.iter().rev() {
        match bak {
            Some(bak_path) => {
                let _ = atomic_replace_file(bak_path, dst);
            }
            None => {
                let _ = fs::remove_file(dst);
            }
        }
    }
}

/// Executes a batch of atomic file writes/replacements transactionally.
///
/// Any existing regular file at a destination is backed up before overwrite. If any operation in
/// the batch fails, every previously applied destination is rolled back in reverse order:
/// overwritten files are restored from their backup and newly created files are removed.
pub fn commit_batch(ops: &[BatchOp]) -> Result<(), String> {
    let mut applied: Vec<(PathBuf, Option<PathBuf>)> = Vec::with_capacity(ops.len());
    for op in ops {
        let dst = op.dst();
        let bak = match backup_existing_file(dst) {
            Ok(b) => b,
            Err(e) => {
                rollback_applied(&applied);
                return Err(e);
            }
        };
        let res =
            match op {
                BatchOp::WriteBytes { dst, bytes } => write_atomic_bytes(dst, bytes)
                    .map_err(|e| format!("write {}: {e}", dst.display())),
                BatchOp::ReplaceFile { src, dst } => atomic_replace_file(src, dst)
                    .map_err(|e| format!("install {}: {e}", dst.display())),
            };
        if let Err(e) = res {
            // `dst` itself was not replaced; remove its unused backup before rolling back prior ops.
            if let Some(bak_path) = bak {
                let _ = fs::remove_file(bak_path);
            }
            rollback_applied(&applied);
            return Err(e);
        }
        applied.push((dst.to_path_buf(), bak));
    }
    for (_, bak) in applied {
        if let Some(bak_path) = bak {
            let _ = fs::remove_file(bak_path);
        }
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn is_process_alive(pid: u32) -> bool {
    use std::ffi::c_void;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_INVALID_PARAMETER: i32 = 87;

    // SAFETY: Standard Win32 `kernel32` process query and handle APIs (`OpenProcess`,
    // `GetExitCodeProcess`, `CloseHandle`).
    unsafe extern "system" {
        fn OpenProcess(
            dw_desired_access: u32,
            b_inherit_handle: i32,
            dw_process_id: u32,
        ) -> *mut c_void;
        fn GetExitCodeProcess(h_process: *mut c_void, lp_exit_code: *mut u32) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    if pid == 0 {
        return false;
    }
    // SAFETY: Standard Win32 query handle lookup by PID.
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h.is_null() {
        return match io::Error::last_os_error().raw_os_error() {
            Some(ERROR_INVALID_PARAMETER) => false,
            Some(ERROR_ACCESS_DENIED) => true,
            _ => true,
        };
    }
    let mut code: u32 = 0;
    // SAFETY: `h` is a valid process handle and `code` is writable.
    let ok = unsafe { GetExitCodeProcess(h, &mut code) };
    // SAFETY: `h` is non-null and owned here.
    unsafe {
        CloseHandle(h);
    }
    if ok == 0 { true } else { code == STILL_ACTIVE }
}

#[cfg(any(unix, test))]
fn validate_posix_pid(pid: u32) -> Option<i32> {
    let raw_pid = i32::try_from(pid).ok()?;
    if raw_pid <= 0 {
        return None;
    }
    Some(raw_pid)
}

#[cfg(unix)]
pub(crate) fn is_process_alive(pid: u32) -> bool {
    let Some(raw_pid) = validate_posix_pid(pid) else {
        return false;
    };
    // SAFETY: Standard POSIX `kill(2)` C ABI taking `pid_t` (`i32`) and signal (`i32`).
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    // SAFETY: `raw_pid` is validated by `validate_posix_pid` to be strictly positive
    // (`1..=i32::MAX`), so `kill(raw_pid, 0)` probes only a single process without ever
    // targeting process group `0` or `-1` and sends no signal.
    let rc = unsafe { kill(raw_pid, 0) };
    if rc == 0 {
        return true;
    }
    match io::Error::last_os_error().raw_os_error() {
        Some(3) => false, // ESRCH on macOS/Linux
        Some(1) => true,  // EPERM
        _ => true,
    }
}

/// Removes orphaned `.run-stage-<pid>-*` staging folders under `<root>/<class>/<char>/sims/`
/// whose owning `<pid>` is no longer running. Active processes and the current PID are untouched.
pub fn sweep_stale_staging_dirs(root: &Path) -> usize {
    let mut swept = 0usize;
    let cur_pid = std::process::id();
    let Ok(classes) = fs::read_dir(root) else {
        return 0;
    };
    for class_entry in classes.flatten() {
        let Ok(chars) = fs::read_dir(class_entry.path()) else {
            continue;
        };
        for char_entry in chars.flatten() {
            let sims_dir = char_entry.path().join("sims");
            let Ok(entries) = fs::read_dir(&sims_dir) else {
                continue;
            };
            for e in entries.flatten() {
                let path = e.path();
                if !path.is_dir() {
                    continue;
                }
                let name = e.file_name();
                let Some(name_str) = name.to_str() else {
                    continue;
                };
                let Some(rest) = name_str.strip_prefix(".run-stage-") else {
                    continue;
                };
                let Some(pid_str) = rest.split('-').next() else {
                    continue;
                };
                let Ok(pid) = pid_str.parse::<u32>() else {
                    continue;
                };
                if pid == cur_pid || is_process_alive(pid) {
                    continue;
                }
                if fs::remove_dir_all(&path).is_ok() {
                    swept += 1;
                }
            }
        }
    }
    swept
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    #[test]
    fn b1_write_atomic_bytes_concurrent_and_leftover_tmp_ignored_by_discover() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_b1_atomic_concurrent_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let dir_target = base.join("is_a_dir");
        fs::create_dir_all(&dir_target).unwrap();
        assert!(write_atomic_bytes(&dir_target, b"hello").is_err());
        let leftover_tmps: Vec<_> = fs::read_dir(&base)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(
            leftover_tmps.is_empty(),
            "leftover tmp files: {leftover_tmps:?}"
        );

        let out_dir = base.join("rogue").join("sub_test").join("sims").join("out");
        fs::create_dir_all(&out_dir).unwrap();
        fs::write(out_dir.join(".scan_1t.json.tmp-999-123"), b"{corrupt").unwrap();
        let stale_stage = base
            .join("rogue")
            .join("sub_test")
            .join("sims")
            .join(".run-stage-999-1");
        fs::create_dir_all(&stale_stage).unwrap();
        fs::write(stale_stage.join("partial_1t.json"), b"{corrupt").unwrap();
        let valid_json = r#"{"version":"1210-01","sim":{"options":{"fight_style":"Patchwerk","desired_targets":1},"players":[{"name":"Nem","specialization":"Subtlety Rogue","collected_data":{"dps":{"mean":100000.0,"mean_std_dev":50.0}}}]}}"#;
        fs::write(out_dir.join("scan_1t.json"), valid_json).unwrap();
        let chars = engine::runs::discover(&base);
        assert_eq!(chars.len(), 1);
        assert_eq!(chars[0].runs.len(), 1);
        assert_eq!(chars[0].runs[0].id, "scan");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn b1_write_atomic_with_storage_full_preserves_existing_file_and_cleans_tmp() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_b1_storage_full_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let dst = base.join("settings.json");
        write_atomic_bytes(&dst, br#"{"setup_banner_dismissed":true}"#).unwrap();

        let err = write_atomic_with(&dst, |f| {
            f.write_all(b"{\"partial\":")?;
            Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "simulated disk full",
            ))
        })
        .unwrap_err();
        assert!(
            err.contains("simulated disk full"),
            "unexpected error: {err}"
        );

        assert_eq!(
            fs::read_to_string(&dst).unwrap(),
            r#"{"setup_banner_dismissed":true}"#
        );
        let leftover: Vec<_> = fs::read_dir(&base)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftover.is_empty(), "leftover tmp files: {leftover:?}");

        let mut handles = Vec::new();
        for i in 0..8 {
            let p = base.join(format!("concurrent_{i}.dat"));
            handles.push(std::thread::spawn(move || {
                for j in 0..10 {
                    write_atomic_bytes(&p, format!("val-{i}-{j}").as_bytes()).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let leftover2: Vec<_> = fs::read_dir(&base)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(
            leftover2.is_empty(),
            "leftover tmp files after concurrent writes: {leftover2:?}"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn p1_8_sweep_stale_staging_dirs_cleans_dead_pids_and_keeps_live_pids() {
        let root =
            std::env::temp_dir().join(format!("nem_sim_coach_p1_8_sweep_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let sims_dir = root.join("rogue").join("subtlety_nem").join("sims");
        fs::create_dir_all(&sims_dir).unwrap();

        let mut dead_child = if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.args(["/C", "exit 0"]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", "exit 0"]);
            c
        }
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
        let dead_pid = dead_child.id();
        let _ = dead_child.wait();
        assert!(!is_process_alive(dead_pid));
        assert!(is_process_alive(std::process::id()));

        let stale = sims_dir.join(format!(".run-stage-{dead_pid}-12345-1"));
        let active = sims_dir.join(format!(".run-stage-{}-12345-2", std::process::id()));
        let normal = sims_dir.join("out");
        fs::create_dir_all(&stale).unwrap();
        fs::create_dir_all(&active).unwrap();
        fs::create_dir_all(&normal).unwrap();

        let swept = sweep_stale_staging_dirs(&root);
        assert_eq!(swept, 1);
        assert!(!stale.exists());
        assert!(active.is_dir());
        assert!(normal.is_dir());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn commit_batch_rolls_back_fresh_and_overwritten_two_file_install_on_failure() {
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_atomic_batch_rollback_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        // 1. Fresh-file two-file ReplaceFile install: op 2 fails (missing src) -> op 1 removed!
        let stage1 = StagingDir::create(&base, "rb-stage").unwrap();
        let src1 = stage1.path().join("rb_instances.json");
        fs::write(&src1, b"[{\"id\":1}]").unwrap();
        let dst1 = base.join("rb_instances.json");
        let dst2 = base.join("rb_equippable-items.json");
        let err = commit_batch(&[
            BatchOp::ReplaceFile {
                src: src1,
                dst: dst1.clone(),
            },
            BatchOp::ReplaceFile {
                src: stage1.path().join("missing_equippable.json"),
                dst: dst2.clone(),
            },
        ])
        .unwrap_err();
        assert!(err.contains("install"));
        assert!(
            !dst1.exists(),
            "fresh file 1 must be removed on batch rollback"
        );
        assert!(!dst2.exists());
        drop(stage1);

        // 2. Overwrite two-file Raidbots install: both files exist beforehand; op 1 overwrites
        //    rb_instances.json, op 2 fails -> rb_instances.json MUST be restored byte-for-byte
        //    to its original v1 contents, rb_equippable-items.json stays v1, and zero .bak files remain!
        write_atomic_bytes(&dst1, b"ORIGINAL_INSTANCES_V1").unwrap();
        write_atomic_bytes(&dst2, b"ORIGINAL_ITEMS_V1").unwrap();

        let stage2 = StagingDir::create(&base, "rb-stage").unwrap();
        let new_src1 = stage2.path().join("rb_instances.json");
        fs::write(&new_src1, b"UPDATED_INSTANCES_V2").unwrap();
        let err2 = commit_batch(&[
            BatchOp::ReplaceFile {
                src: new_src1,
                dst: dst1.clone(),
            },
            BatchOp::ReplaceFile {
                src: stage2.path().join("missing_equippable_v2.json"),
                dst: dst2.clone(),
            },
        ])
        .unwrap_err();
        assert!(err2.contains("install"));
        assert_eq!(
            fs::read(&dst1).unwrap(),
            b"ORIGINAL_INSTANCES_V1",
            "overwrite rollback must restore original file 1 byte-for-byte"
        );
        assert_eq!(
            fs::read(&dst2).unwrap(),
            b"ORIGINAL_ITEMS_V1",
            "untouched file 2 must remain intact"
        );
        let stage2_path = stage2.path().to_path_buf();
        drop(stage2);
        assert!(!stage2_path.exists(), "StagingDir must clean up on Drop");

        let leftovers: Vec<_> = fs::read_dir(&base)
            .unwrap()
            .flatten()
            .filter(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.contains(".bak-") || n.contains(".tmp-")
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "leftover backup/tmp files: {leftovers:?}"
        );

        // 3. Successful two-file overwrite replaces both atomically and leaves zero .bak files.
        let stage3 = StagingDir::create(&base, "rb-stage").unwrap();
        let ok_src1 = stage3.path().join("rb_instances.json");
        let ok_src2 = stage3.path().join("rb_equippable-items.json");
        fs::write(&ok_src1, b"UPDATED_INSTANCES_V2").unwrap();
        fs::write(&ok_src2, b"UPDATED_ITEMS_V2").unwrap();
        commit_batch(&[
            BatchOp::ReplaceFile {
                src: ok_src1,
                dst: dst1.clone(),
            },
            BatchOp::ReplaceFile {
                src: ok_src2,
                dst: dst2.clone(),
            },
        ])
        .unwrap();
        assert_eq!(fs::read(&dst1).unwrap(), b"UPDATED_INSTANCES_V2");
        assert_eq!(fs::read(&dst2).unwrap(), b"UPDATED_ITEMS_V2");
        let leftovers_ok: Vec<_> = fs::read_dir(&base)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".bak-"))
            .collect();
        assert!(
            leftovers_ok.is_empty(),
            "leftover .bak files after success: {leftovers_ok:?}"
        );

        assert_eq!(ymd(UNIX_EPOCH), "1970-01-01");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn posix_pid_validation_and_process_alive_reject_zero_and_overflow_boundaries() {
        assert_eq!(validate_posix_pid(0), None);
        assert_eq!(validate_posix_pid(1), Some(1));
        assert_eq!(validate_posix_pid(i32::MAX as u32), Some(i32::MAX));
        assert_eq!(validate_posix_pid((i32::MAX as u32) + 1), None);
        assert_eq!(validate_posix_pid(u32::MAX), None);

        assert!(!is_process_alive(0));
        assert!(!is_process_alive((i32::MAX as u32) + 1));
        assert!(!is_process_alive(u32::MAX));
    }
}
