//! `simcoach report <char-dir> <run> [m+|raid|both]` prints a ranked table, for checking the
//! engine against `shared/lib/report.py`.
use engine::items::ItemDb;
use engine::rank::{self, Context, Focus, Inputs};
use engine::runs;
use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) != Some("report") || args.len() < 3 {
        eprintln!("usage: simcoach report <char-dir> <run-id> [m+|raid|both] [--raidbots <dir>]");
        std::process::exit(2);
    }
    let dir = PathBuf::from(&args[1]);
    let focus = match args.get(3).map(String::as_str) {
        Some("raid") => Focus::Raid,
        Some("both") => Focus::Both,
        _ => Focus::MPlus,
    };
    let root = dir.parent().and_then(|p| p.parent()).map(PathBuf::from);
    let chars = root.as_deref().map(runs::discover).unwrap_or_default();
    let Some(ch) = chars.iter().find(|c| c.dir == dir) else {
        eprintln!("no runs found for {}", dir.display());
        std::process::exit(1);
    };
    let Some(run) = ch.runs.iter().find(|r| r.id == args[2]) else {
        eprintln!(
            "run '{}' not found; runs: {}",
            args[2],
            ch.runs
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        std::process::exit(1);
    };
    let mut db =
        ItemDb::from_candidates(&ch.sims_dir().join("candidates.json")).unwrap_or_default();
    if let Some(pos) = args.iter().position(|a| a == "--raidbots")
        && let Some(d) = args.get(pos + 1)
    {
        match ItemDb::from_raidbots(&PathBuf::from(d)) {
            Ok(rb) => db.merge(rb),
            Err(e) => eprintln!("raidbots: {e}"),
        }
    }
    let inputs = Inputs::load(&run.dir);
    let rep = rank::build(
        run,
        &Context {
            db: &db,
            inputs: &inputs,
        },
        focus,
    );
    println!(
        "{} {} run={} focus={} kind={:?}",
        rep.player,
        rep.spec,
        rep.run_id,
        focus.label(),
        rep.kind
    );
    for (t, b) in &rep.baselines {
        println!("  baseline {:>3} {:>10.0} +-{:.0}", t.code(), b.mean, b.err);
    }
    for e in &rep.stage_errors {
        println!("  stage error: {e}");
    }
    for r in &rep.rows {
        let cols: Vec<String> = rep
            .baselines
            .keys()
            .map(|t| {
                r.deltas
                    .get(t)
                    .map(|d| format!("{:+6.2}", d.pct))
                    .unwrap_or("     -".into())
            })
            .collect();
        let s = r
            .score
            .map(|s| format!("{:+6.2} +-{:.2}", s.pct, s.err))
            .unwrap_or_default();
        println!(
            "{:42.42} {:9} {} | {} {}{}",
            r.title,
            r.origin.label(),
            cols.join(" "),
            s,
            if r.noise() { "NOISE" } else { "" },
            if r.mapped { "" } else { " unmapped" }
        );
    }
    println!("-- farm");
    for f in rank::farm_sources(&rep) {
        println!(
            "{:30} {:7} upgrades={} best={:+.2} sum={:+.2} noise={}",
            f.name,
            f.kind.label(),
            f.upgrades,
            f.best,
            f.sum,
            f.noise
        );
    }
    let t = rank::default_targets(&rep);
    match rank::ksl_string(&rep, &t) {
        Ok(s) => println!("-- ksl ({} items)\n{s}", t.len()),
        Err(e) => println!("-- ksl: {e}"),
    }
}
