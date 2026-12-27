//! `alert check` of the real program, offline.

mod offline;

use offline::offline;
use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Output};

struct Folder(PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Folder {
    fn new(tag: &str, settings: &str) -> Self {
        let name = format!("stockwise-alert-once-{tag}-{}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(folder.join("data")).unwrap();
        std::fs::write(folder.join("stockwise.toml"), settings).unwrap();
        Self(folder)
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
        command
            .args(args)
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env("STOCKWISE_DATA_DIR", self.0.join("data"))
            .env_remove("STOCKWISE_ALERT_WEBHOOK")
            .env_remove("CLICOLOR_FORCE")
            .env("NO_COLOR", "1");
        offline(&mut command).output().unwrap()
    }
}

const ALERTS: &str = "[[alerts]]\nwhen = \"AAPL > 350\"\n\n\
                      [[alerts]]\nwhen = \"COINBASE:BTC-USD spread > 0.05%\"\n";

#[test]
fn a_share_without_an_answer_is_named_and_ends_with_exit_code_1() {
    let folder = Folder::new("silent", ALERTS);
    let out = folder.run(&["--json", "alert", "check"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let found: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(found["alerts"][0]["result"], "not_checked");
    assert_eq!(found["alerts"][1]["result"], "left_out");
    let error = String::from_utf8(out.stderr).unwrap();
    let error: Value = serde_json::from_str(error.lines().last().unwrap()).unwrap();
    let message = error["error"]["message"].as_str().unwrap();
    assert!(message.contains("1 of 2 alerts could not be checked (`AAPL > 350`"));
    assert!(folder.0.join("data/alerts.db").exists());
}

#[test]
fn a_dry_run_makes_no_file() {
    let folder = Folder::new("dry", ALERTS);
    let out = folder.run(&["alert", "check", "--dry-run"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("nothing was sent, and nothing was saved"));
    assert!(!folder.0.join("data/alerts.db").exists());
}

#[test]
fn settings_without_alerts_and_a_bad_one_are_refused() {
    for (tag, settings, want) in [
        ("none", "", "no `[[alerts]]`"),
        (
            "bad",
            "[[alerts]]\nwhen = \"AAPL above 3\"\n",
            "AAPL above 3",
        ),
    ] {
        let folder = Folder::new(tag, settings);
        let out = folder.run(&["--json", "alert", "check"]);
        assert_eq!(out.status.code(), Some(1));
        let error: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(error["error"]["code"], "invalid_input");
        let message = error["error"]["message"].as_str().unwrap();
        assert!(message.contains(want), "{message}");
    }
}
