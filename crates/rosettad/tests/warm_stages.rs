//! The warm start's two stage lines under `--json --profile`: each runtime's
//! first tail (`warm-tail`), then each runtime's inventory (`warm-skim`), every
//! tail before any inventory. Without `--profile` neither is printed. The real
//! binary over two ground-truth fixture roots of one kind: the native root
//! and an enrolled one.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let destination = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &destination);
        } else {
            std::fs::copy(entry.path(), destination).unwrap();
        }
    }
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../groundtruth/claude-code/fixtures/2.1.241")
        .join(name)
        .join("claude-config")
}

struct Bench {
    _temp: tempfile::TempDir,
    home: PathBuf,
    db: PathBuf,
    enroll: PathBuf,
}

impl Bench {
    /// Two runtimes of one kind, imported by a finite serve.
    fn imported() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        copy_tree(&fixture("basic-chat"), &home.join(".claude"));
        let enrolled = temp.path().join("roots/claude-code/a1");
        copy_tree(&fixture("tool-use"), &enrolled);
        let enroll = temp.path().join("enroll.json");
        let file = serde_json::json!({
            "format": 1,
            "enabled_kinds": ["claude-code"],
            "runtimes": [{"kind": "claude-code", "data_root": enrolled.to_string_lossy()}],
        });
        std::fs::write(&enroll, serde_json::to_vec(&file).unwrap()).unwrap();
        let bench = Self {
            db: temp.path().join("index/rosetta.db"),
            _temp: temp,
            home,
            enroll,
        };
        let output = bench.serve_once(&[]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        bench
    }

    /// One finite serve (`--ticks 0`): it takes the start's whole path to
    /// its live loop, then stops.
    fn serve_once(&self, extra: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rosettad"))
            .args(["serve", "--db", self.db.to_str().unwrap()])
            .args(["--home", self.home.to_str().unwrap()])
            .args(["--enroll", self.enroll.to_str().unwrap()])
            .args(["--addr", "127.0.0.1:0", "--ticks", "0"])
            .args(extra)
            .output()
            .unwrap()
    }
}

/// The `serve` stage lines of one run, in printed order.
fn stages(output: &Output) -> Vec<serde_json::Value> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|event| event["event"] == "stage-profile" && event["command"] == "serve")
        .collect()
}

#[test]
fn a_warm_start_prints_each_runtimes_tail_then_each_inventory() {
    let bench = Bench::imported();
    let lines = stages(&bench.serve_once(&["--json", "--profile"]));
    // What a failure prints: each line's stage and agent, not its report.
    let order: Vec<String> = lines
        .iter()
        .map(|event| format!("{}({})", event["stage"], event["agent"]))
        .collect();
    let positions = |stage: &str| -> Vec<usize> {
        lines
            .iter()
            .enumerate()
            .filter(|(_, event)| event["stage"] == stage)
            .map(|(index, _)| index)
            .collect()
    };
    let tails = positions("warm-tail");
    let skims = positions("warm-skim");
    assert_eq!(tails.len(), 2, "one first tail per runtime: {order:?}");
    assert_eq!(skims.len(), 2, "one inventory per runtime: {order:?}");
    assert!(
        tails.iter().max() < skims.iter().min(),
        "every runtime is tailed before any inventory is taken: {order:?}"
    );
    let catch_ups = positions("live-catch-up");
    assert!(
        skims.iter().max() < catch_ups.iter().min(),
        "the inventories come before the live catch-ups: {order:?}"
    );
    for index in tails.iter().chain(&skims) {
        let line = &lines[*index];
        assert_eq!(line["agent"], "claude-code", "{line}");
        assert!(
            line["wallMs"].as_f64().is_some_and(|ms| ms >= 0.0),
            "{line}"
        );
        assert!(
            line["report"]
                .as_str()
                .is_some_and(|report| report.contains("files skimmed")),
            "{line}"
        );
    }
}

#[test]
fn without_profile_no_warm_stage_line_is_printed() {
    let bench = Bench::imported();
    for flags in [&["--json"][..], &[][..]] {
        let output = bench.serve_once(flags);
        assert!(output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            !stdout.contains("warm-tail") && !stdout.contains("warm-skim"),
            "{flags:?}: {stdout}"
        );
    }
}
