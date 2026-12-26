//! `simcoach report <char-dir> <run> [m+|raid|both]` prints a ranked table, for checking the
//! engine against `shared/lib/report.py`.
use engine::items::ItemDb;
use engine::rank::{self, Context, Focus, Inputs};
use engine::runs;
use std::path::PathBuf;

const USAGE: &str = "usage: simcoach report <char-dir> <run-id> [m+|raid|both] [--raidbots <dir>]";

enum Action {
    Help,
    Report {
        dir: PathBuf,
        run_id: String,
        focus: Focus,
        raidbots: Option<PathBuf>,
    },
}

fn parse_args(args: &[String]) -> Result<Action, String> {
    let Some(cmd) = args.first().map(String::as_str) else {
        return Err("missing command".to_string());
    };
    if matches!(cmd, "-h" | "--help") {
        if args.len() == 1 {
            return Ok(Action::Help);
        }
        return Err(format!("unexpected argument '{}'", args[1]));
    }
    if cmd != "report" {
        return if cmd.starts_with('-') {
            Err(format!("unknown option '{cmd}'"))
        } else {
            Err(format!("unknown command '{cmd}'"))
        };
    }
    if args.len() == 2 && matches!(args[1].as_str(), "-h" | "--help") {
        return Ok(Action::Help);
    }

    let mut positionals: Vec<&str> = Vec::new();
    let mut raidbots: Option<PathBuf> = None;
    let mut i = 1;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--raidbots" {
            if raidbots.is_some() {
                return Err("duplicate option '--raidbots'".to_string());
            }
            let Some(val) = args.get(i + 1).map(String::as_str) else {
                return Err("missing value for '--raidbots'".to_string());
            };
            if val.is_empty() || val.starts_with('-') {
                return Err("missing value for '--raidbots'".to_string());
            }
            raidbots = Some(PathBuf::from(val));
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--raidbots=") {
            if raidbots.is_some() {
                return Err("duplicate option '--raidbots'".to_string());
            }
            if val.is_empty() || val.starts_with('-') {
                return Err("missing value for '--raidbots'".to_string());
            }
            raidbots = Some(PathBuf::from(val));
            i += 1;
        } else if arg.starts_with('-') {
            return Err(format!("unknown option '{arg}'"));
        } else {
            positionals.push(arg);
            i += 1;
        }
    }

    if positionals.is_empty() {
        return Err("missing required arguments <char-dir> and <run-id>".to_string());
    }
    if positionals.len() == 1 {
        return Err("missing required argument <run-id>".to_string());
    }
    if positionals.len() > 3 {
        return Err(format!("unexpected argument '{}'", positionals[3]));
    }

    let focus = match positionals.get(2).copied() {
        None | Some("m+") => Focus::MPlus,
        Some("raid") => Focus::Raid,
        Some("both") => Focus::Both,
        Some(other) => {
            return Err(format!(
                "invalid focus '{other}' (expected m+, raid, or both)"
            ));
        }
    };

    Ok(Action::Report {
        dir: PathBuf::from(positionals[0]),
        run_id: positionals[1].to_string(),
        focus,
        raidbots,
    })
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (dir, run_id, focus, raidbots) = match parse_args(&args) {
        Ok(Action::Help) => {
            println!("{USAGE}");
            return;
        }
        Ok(Action::Report {
            dir,
            run_id,
            focus,
            raidbots,
        }) => (dir, run_id, focus, raidbots),
        Err(msg) => {
            eprintln!("error: {msg}\n{USAGE}");
            std::process::exit(2);
        }
    };
    let root = dir.parent().and_then(|p| p.parent()).map(PathBuf::from);
    let chars = root.as_deref().map(runs::discover).unwrap_or_default();
    let Some(ch) = chars.iter().find(|c| c.dir == dir) else {
        eprintln!("no runs found for {}", dir.display());
        std::process::exit(1);
    };
    let Some(run) = ch.runs.iter().find(|r| r.id == run_id) else {
        eprintln!(
            "run '{run_id}' not found; runs: {}",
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
    if let Some(d) = raidbots {
        match ItemDb::from_raidbots(&d) {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| (*x).to_string()).collect()
    }

    #[test]
    fn parse_args_handles_help_and_missing_or_unknown_commands() {
        assert_eq!(
            parse_args(&s(&[])).err().as_deref(),
            Some("missing command")
        );
        assert!(matches!(parse_args(&s(&["-h"])), Ok(Action::Help)));
        assert!(matches!(parse_args(&s(&["--help"])), Ok(Action::Help)));
        assert!(matches!(
            parse_args(&s(&["report", "-h"])),
            Ok(Action::Help)
        ));
        assert!(matches!(
            parse_args(&s(&["report", "--help"])),
            Ok(Action::Help)
        ));
        assert_eq!(
            parse_args(&s(&["--help", "extra"])).err().as_deref(),
            Some("unexpected argument 'extra'")
        );
        assert_eq!(
            parse_args(&s(&["bogus"])).err().as_deref(),
            Some("unknown command 'bogus'")
        );
        assert_eq!(
            parse_args(&s(&["--bogus"])).err().as_deref(),
            Some("unknown option '--bogus'")
        );
    }

    #[test]
    fn parse_args_validates_positionals_focus_and_raidbots_flags() {
        match parse_args(&s(&["report", "rogue/sub", "scan"])).unwrap() {
            Action::Report {
                dir,
                run_id,
                focus,
                raidbots,
            } => {
                assert_eq!(dir, PathBuf::from("rogue/sub"));
                assert_eq!(run_id, "scan");
                assert_eq!(focus, Focus::MPlus);
                assert_eq!(raidbots, None);
            }
            Action::Help => panic!("expected Report action"),
        }

        for (raw_focus, expected) in [
            ("m+", Focus::MPlus),
            ("raid", Focus::Raid),
            ("both", Focus::Both),
        ] {
            match parse_args(&s(&[
                "report",
                "hunter/mm",
                "r1",
                raw_focus,
                "--raidbots",
                "shared/raidbots",
            ]))
            .unwrap()
            {
                Action::Report {
                    focus, raidbots, ..
                } => {
                    assert_eq!(focus, expected);
                    assert_eq!(raidbots, Some(PathBuf::from("shared/raidbots")));
                }
                Action::Help => panic!("expected Report action"),
            }
        }

        match parse_args(&s(&[
            "report",
            "--raidbots=rb_dir",
            "hunter/mm",
            "r2",
            "raid",
        ]))
        .unwrap()
        {
            Action::Report {
                dir,
                run_id,
                focus,
                raidbots,
            } => {
                assert_eq!(dir, PathBuf::from("hunter/mm"));
                assert_eq!(run_id, "r2");
                assert_eq!(focus, Focus::Raid);
                assert_eq!(raidbots, Some(PathBuf::from("rb_dir")));
            }
            Action::Help => panic!("expected Report action"),
        }
    }

    #[test]
    fn parse_args_rejects_malformed_flags_duplicates_and_bad_focus() {
        assert_eq!(
            parse_args(&s(&["report"])).err().as_deref(),
            Some("missing required arguments <char-dir> and <run-id>")
        );
        assert_eq!(
            parse_args(&s(&["report", "rogue/sub"])).err().as_deref(),
            Some("missing required argument <run-id>")
        );
        assert_eq!(
            parse_args(&s(&["report", "rogue/sub", "r1", "raid", "extra"]))
                .err()
                .as_deref(),
            Some("unexpected argument 'extra'")
        );
        assert_eq!(
            parse_args(&s(&["report", "rogue/sub", "r1", "pvp"]))
                .err()
                .as_deref(),
            Some("invalid focus 'pvp' (expected m+, raid, or both)")
        );
        assert_eq!(
            parse_args(&s(&["report", "rogue/sub", "r1", "--raidbots"]))
                .err()
                .as_deref(),
            Some("missing value for '--raidbots'")
        );
        assert_eq!(
            parse_args(&s(&["report", "rogue/sub", "r1", "--raidbots="]))
                .err()
                .as_deref(),
            Some("missing value for '--raidbots'")
        );
        assert_eq!(
            parse_args(&s(&["report", "rogue/sub", "r1", "--raidbots", "--other"]))
                .err()
                .as_deref(),
            Some("missing value for '--raidbots'")
        );
        assert_eq!(
            parse_args(&s(&["report", "rogue/sub", "r1", "--raidbots=-bad"]))
                .err()
                .as_deref(),
            Some("missing value for '--raidbots'")
        );
        assert_eq!(
            parse_args(&s(&[
                "report",
                "--raidbots",
                "a",
                "--raidbots=b",
                "rogue/sub",
                "r1",
            ]))
            .err()
            .as_deref(),
            Some("duplicate option '--raidbots'")
        );
        assert_eq!(
            parse_args(&s(&[
                "report",
                "--raidbots=a",
                "--raidbots",
                "b",
                "rogue/sub",
                "r1",
            ]))
            .err()
            .as_deref(),
            Some("duplicate option '--raidbots'")
        );
        assert_eq!(
            parse_args(&s(&["report", "rogue/sub", "r1", "--nope"]))
                .err()
                .as_deref(),
            Some("unknown option '--nope'")
        );
    }
}
