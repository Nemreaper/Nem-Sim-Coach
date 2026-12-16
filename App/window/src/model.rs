//! Background loader: finds characters and runs, builds reports, and re-reads a run when its
//! files change. The window never touches the disk itself.
use engine::items::ItemDb;
use engine::rank::{self, Context, Focus, Inputs, Report, RunKind};
use engine::runs::{self, Run};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, SystemTime};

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

/// Finds the simming root: the folder holding `shared/raidbots`, searched upward from the
/// executable and the current folder.
pub fn find_root(arg: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(a) = arg {
        return Some(a);
    }
    let mut starts = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        starts.push(exe);
    }
    if let Ok(cwd) = std::env::current_dir() {
        starts.push(cwd);
    }
    for s in starts {
        let mut d: Option<&Path> = Some(&s);
        while let Some(p) = d {
            if p.join("shared").join("raidbots").is_dir() {
                return Some(p.to_path_buf());
            }
            d = p.parent();
        }
    }
    None
}
