//! Background loader: finds characters and runs, builds reports, and re-reads a run when its
//! files change. The window never touches the disk itself.
use engine::items::ItemDb;
use engine::rank::{self, Context, Focus, Inputs, Report, RunKind};
use engine::runs::{self, Run};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, SystemTime};

/// Canonical persistent application data directory name across platforms.
pub const APP_DATA_DIR_NAME: &str = "NemSimCoach";

#[derive(Clone)]
pub struct RunData {
    pub run: Run,
    pub report: Report,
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
    pub runs: Vec<RunData>,
}

impl CharData {
    pub fn name(&self) -> String {
        self.runs
            .iter()
            .map(|r| r.report.player.clone())
            .find(|p| !p.is_empty())
            .unwrap_or_else(|| self.key.clone())
    }
    pub fn spec(&self) -> String {
        self.runs
            .iter()
            .map(|r| r.report.spec.clone())
            .find(|p| !p.is_empty())
            .unwrap_or_default()
    }
    /// The run the overview opens on: a run with a meta file first, then one with drops,
    /// then the newest gear run.
    pub fn default_gear(&self) -> Option<&RunData> {
        self.runs
            .iter()
            .filter(|r| r.report.kind == RunKind::Gear)
            .max_by_key(|r| (r.run.meta.is_some(), r.has_drops(), r.run.modified))
    }
    pub fn latest_talents(&self) -> Option<&RunData> {
        self.runs
            .iter()
            .filter(|r| r.report.kind == RunKind::Talents)
            .max_by_key(|r| r.run.modified)
    }
    pub fn find(&self, id: &str) -> Option<&RunData> {
        self.runs.iter().find(|r| r.run.id == id)
    }
}

pub struct Snapshot {
    pub chars: Vec<CharData>,
    pub raidbots: bool,
}

pub enum Msg {
    Snapshot(Snapshot),
    Status(String),
}

/// Starts the loader thread.
pub fn start(root: PathBuf, ctx: eframe::egui::Context) -> Receiver<Msg> {
    let (tx, rx) = channel();
    std::thread::spawn(move || run_loop(root, tx, ctx));
    rx
}

fn stamp(run: &Run) -> Vec<SystemTime> {
    let mt = |p: &Path| {
        std::fs::metadata(p)
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH)
    };
    let mut v: Vec<SystemTime> = run.stages.values().map(|p| mt(p)).collect();
    if let Some(m) = &run.meta {
        v.push(mt(m));
    }
    v
}

fn run_loop(root: PathBuf, tx: Sender<Msg>, ctx: eframe::egui::Context) {
    let mut db_by_char: HashMap<String, ItemDb> = HashMap::new();
    let mut raidbots: Option<ItemDb> = None;
    let mut raidbots_tried = false;
    // (char key, run id) -> (stamp, report)
    let mut cache: HashMap<(String, String), (Vec<SystemTime>, Report)> = HashMap::new();
    let mut inputs_cache: HashMap<PathBuf, (SystemTime, Inputs)> = HashMap::new();
    let mut first = true;
    loop {
        let chars = runs::discover(&root);
        let mut out = Vec::new();
        let mut changed = first;
        for ch in &chars {
            let db = db_by_char.entry(ch.key.clone()).or_insert_with(|| {
                let mut db = ItemDb::from_candidates(&ch.sims_dir().join("candidates.json"))
                    .unwrap_or_default();
                if let Some(rb) = &raidbots {
                    db.merge(rb.clone());
                }
                db
            });
            let mut runs_out = Vec::new();
            for run in &ch.runs {
                let key = (ch.key.clone(), run.id.clone());
                let st = stamp(run);
                let fresh = cache.get(&key).is_some_and(|(s, _)| *s == st);
                if !fresh {
                    let dir_m = std::fs::metadata(&run.dir)
                        .and_then(|m| m.modified())
                        .unwrap_or(SystemTime::UNIX_EPOCH);
                    let ok = inputs_cache.get(&run.dir).is_some_and(|(m, _)| *m == dir_m);
                    if !ok {
                        inputs_cache.insert(run.dir.clone(), (dir_m, Inputs::load(&run.dir)));
                    }
                    let inputs = &inputs_cache[&run.dir].1;
                    let report = rank::build(run, &Context { db, inputs }, Focus::MPlus);
                    cache.insert(key.clone(), (st, report));
                    changed = true;
                }
                runs_out.push(RunData {
                    run: run.clone(),
                    report: cache[&key].1.clone(),
                });
            }
            out.push(CharData {
                key: ch.key.clone(),
                dir: ch.dir.clone(),
                runs: runs_out,
            });
        }
        if changed {
            let _ = tx.send(Msg::Snapshot(Snapshot {
                chars: out,
                raidbots: raidbots.is_some(),
            }));
            ctx.request_repaint();
        }
        first = false;
        if !raidbots_tried {
            raidbots_tried = true;
            let dir = root.join("shared").join("raidbots");
            let _ = tx.send(Msg::Status("Reading Raidbots item data…".into()));
            ctx.request_repaint();
            match ItemDb::from_raidbots(&dir) {
                Ok(rb) => {
                    for db in db_by_char.values_mut() {
                        db.merge(rb.clone());
                    }
                    raidbots = Some(rb);
                    cache.clear();
                    let _ = tx.send(Msg::Status(String::new()));
                    continue;
                }
                Err(e) => {
                    let _ = tx.send(Msg::Status(format!(
                        "Raidbots data not read ({e}); item names come from candidates.json"
                    )));
                }
            }
            ctx.request_repaint();
        }
        std::thread::sleep(Duration::from_secs(2));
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

fn find_root_in(arg: Option<PathBuf>, starts: &[PathBuf], fallbacks: &[PathBuf]) -> Option<PathBuf> {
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

/// Finds the simming root: the folder holding `shared/raidbots`, searched upward from the
/// executable and the current folder, then checked in persistent app data / platform fallbacks.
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
    find_root_in(arg, &starts, &fallbacks)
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
        let base = std::env::temp_dir().join(format!(
            "nem_sim_coach_root_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let fallback_root = base.join("Library").join("Application Support").join("NemSimCoach");
        let raidbots_dir = fallback_root.join("shared").join("raidbots");
        std::fs::create_dir_all(&raidbots_dir).unwrap();

        let explicit = PathBuf::from("/explicit/root");
        assert_eq!(
            find_root_in(Some(explicit.clone()), &[], &[fallback_root.clone()]),
            Some(explicit)
        );

        let unrelated = base.join("Applications").join("Nem Sim Coach.app").join("Contents").join("MacOS");
        assert_eq!(
            find_root_in(None, &[unrelated], &[fallback_root.clone()]),
            Some(fallback_root.clone())
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
