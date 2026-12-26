use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

fn simcoach() -> Command {
    Command::new(env!("CARGO_BIN_EXE_simcoach"))
}

struct TempFixture {
    root: PathBuf,
    char_dir: PathBuf,
    raidbots_dir: PathBuf,
}

impl TempFixture {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "simcoach_cli_args_{label}_{}_{}",
            std::process::id(),
            id
        ));
        let char_dir = root.join("hunter").join("test_char");
        let out_dir = char_dir.join("Runs").join("test_run").join("Out");
        fs::create_dir_all(&out_dir).expect("create run Out dir");
        fs::write(
            out_dir.join("1t.json"),
            r#"{
                "version": "1210-01",
                "sim": {
                    "options": { "fight_style": "Patchwerk", "desired_targets": 1 },
                    "players": [{
                        "name": "Testchar",
                        "specialization": "Marksmanship Hunter",
                        "collected_data": { "dps": { "mean": 200000.0, "std_dev": 1000.0, "count": 100 } }
                    }]
                }
            }"#,
        )
        .expect("write minimal stage json");

        let raidbots_dir = root.join("raidbots");
        fs::create_dir_all(&raidbots_dir).expect("create raidbots dir");
        fs::write(raidbots_dir.join("rb_instances.json"), "[]").expect("write rb_instances.json");
        fs::write(raidbots_dir.join("rb_equippable-items.json"), "[]")
            .expect("write rb_equippable-items.json");

        Self {
            root,
            char_dir,
            raidbots_dir,
        }
    }
}

impl Drop for TempFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn help_long_flag_exits_zero() {
    let out = simcoach()
        .arg("--help")
        .output()
        .expect("run simcoach --help");
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("usage: simcoach report"),
        "stdout: {stdout}"
    );
    assert!(
        out.stderr.is_empty(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn help_short_flag_exits_zero() {
    let out = simcoach().arg("-h").output().expect("run simcoach -h");
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("usage: simcoach report"),
        "stdout: {stdout}"
    );
    assert!(
        out.stderr.is_empty(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn report_subcommand_help_exits_zero() {
    for flag in ["-h", "--help"] {
        let out = simcoach()
            .args(["report", flag])
            .output()
            .expect("run simcoach report help");
        assert_eq!(out.status.code(), Some(0), "flag={flag}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("usage: simcoach report"),
            "stdout: {stdout}"
        );
        assert!(
            out.stderr.is_empty(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn invalid_flag_exits_nonzero() {
    let out = simcoach()
        .arg("--bogus")
        .output()
        .expect("run simcoach --bogus");
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unknown option '--bogus'"),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains("usage: simcoach report"),
        "stderr: {stderr}"
    );
}

#[test]
fn no_args_exits_nonzero() {
    let out = simcoach().output().expect("run simcoach with no args");
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("usage: simcoach report"),
        "stderr: {stderr}"
    );
}

#[test]
fn missing_report_args_exits_nonzero() {
    let out = simcoach()
        .arg("report")
        .output()
        .expect("run simcoach report");
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("usage: simcoach report"),
        "stderr: {stderr}"
    );
}

#[test]
fn report_unknown_flag_exits_two() {
    let fx = TempFixture::new("unknown_flag");
    let out = simcoach()
        .arg("report")
        .arg(&fx.char_dir)
        .args(["test_run", "--bogus"])
        .output()
        .expect("run simcoach report --bogus");
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unknown option '--bogus'"),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains("usage: simcoach report"),
        "stderr: {stderr}"
    );
}

#[test]
fn report_missing_raidbots_value_exits_two() {
    let fx = TempFixture::new("missing_raidbots");
    let out = simcoach()
        .arg("report")
        .arg(&fx.char_dir)
        .args(["test_run", "--raidbots"])
        .output()
        .expect("run simcoach report --raidbots");
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("missing value for '--raidbots'"),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains("usage: simcoach report"),
        "stderr: {stderr}"
    );
}

#[test]
fn report_raidbots_followed_by_flag_exits_two() {
    let fx = TempFixture::new("raidbots_flag_val");
    let out = simcoach()
        .arg("report")
        .arg(&fx.char_dir)
        .args(["test_run", "--raidbots", "--bogus"])
        .output()
        .expect("run simcoach report --raidbots --bogus");
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("missing value for '--raidbots'"),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains("usage: simcoach report"),
        "stderr: {stderr}"
    );
}

#[test]
fn report_invalid_focus_and_extra_positional_exit_two() {
    let fx = TempFixture::new("invalid_pos");
    let bad_focus = simcoach()
        .arg("report")
        .arg(&fx.char_dir)
        .args(["test_run", "badfocus"])
        .output()
        .expect("run simcoach report badfocus");
    assert_eq!(bad_focus.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&bad_focus.stderr);
    assert!(
        stderr.contains("invalid focus 'badfocus'"),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains("usage: simcoach report"),
        "stderr: {stderr}"
    );

    let extra = simcoach()
        .arg("report")
        .arg(&fx.char_dir)
        .args(["test_run", "m+", "extra"])
        .output()
        .expect("run simcoach report extra positional");
    assert_eq!(extra.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&extra.stderr);
    assert!(
        stderr.contains("unexpected argument 'extra'"),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains("usage: simcoach report"),
        "stderr: {stderr}"
    );
}

#[test]
fn unknown_subcommand_with_flag_exits_two() {
    let fx = TempFixture::new("discover_bogus");
    let out = simcoach()
        .arg("discover")
        .arg(&fx.char_dir)
        .arg("--bogus")
        .output()
        .expect("run simcoach discover --bogus");
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unknown command 'discover'"),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains("usage: simcoach report"),
        "stderr: {stderr}"
    );
}

#[test]
fn valid_report_with_raidbots_exits_zero() {
    let fx = TempFixture::new("valid_raidbots");
    let out = simcoach()
        .arg("report")
        .arg(&fx.char_dir)
        .args(["test_run", "raid", "--raidbots"])
        .arg(&fx.raidbots_dir)
        .output()
        .expect("run valid simcoach report");
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Testchar Marksmanship Hunter run=test_run focus=Raid"),
        "stdout: {stdout}"
    );
    assert!(
        out.stderr.is_empty(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn valid_report_default_focus_with_raidbots_exits_zero() {
    let fx = TempFixture::new("valid_default_focus");
    let out = simcoach()
        .arg("report")
        .arg(&fx.char_dir)
        .args(["test_run", "--raidbots"])
        .arg(&fx.raidbots_dir)
        .output()
        .expect("run valid simcoach report default focus");
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Testchar Marksmanship Hunter run=test_run focus=M+"),
        "stdout: {stdout}"
    );
    assert!(
        out.stderr.is_empty(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}
