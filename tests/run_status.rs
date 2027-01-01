//! `run --status` as a program, without a connection. The days are in `src/cli/run_status_tests.rs`.
#![cfg(unix)]

mod offline;

use offline::offline;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Home {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-run-status-{tag}-{}", std::process::id());
        let home = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        Self(home)
    }

    fn data(&self) -> PathBuf {
        self.0.join("data")
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
        offline(&mut command)
            .args(args)
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env("STOCKWISE_DATA_DIR", self.data())
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.run(&[&["--json"], args].concat());
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

/// Every file with its text.
fn files(folder: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            files.extend(self::files(&path));
        } else {
            files.insert(path.clone(), std::fs::read(&path).unwrap());
        }
    }
    files
}

#[test]
fn it_needs_no_strategy_and_goes_with_no_other_option() {
    let home = Home::new("options");
    let none = home.json(&["run", "--status"]);
    assert_eq!(
        (&none["strategies"], &none["behind"]),
        (&json!([]), &Value::Null)
    );
    assert_eq!(files(&home.data()), BTreeMap::new());
    for args in [
        &["run"][..],
        &["run", "--once"],
        &["run", "sma-cross", "--status", "--once"],
        &["run", "sma-cross", "--status", "--live"],
        &["run", "--status", "--symbols", "AAPL"],
    ] {
        let out = home.run(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
    }
    let csv = home.run(&["--csv", "run", "--status"]);
    assert!(!csv.status.success());
}

#[test]
fn it_only_reads_and_says_without_a_connection_that_it_does_not_know() {
    let home = Home::new("reads");
    std::fs::create_dir_all(home.data()).unwrap();
    // An account of an earlier version stays one.
    let account = rusqlite::Connection::open(home.data().join("paper.db")).unwrap();
    let sql = include_str!("../crates/stockwise-engine/tests/fixtures/paper_format_5.sql");
    account.execute_batch(sql).unwrap();
    drop(account);
    let runs = home.data().join("run-history");
    std::fs::create_dir_all(&runs).unwrap();
    let start = json!({"start": {
        "started_ns": 1_798_149_600_000_000_000_i64,
        "strategy": "sma-cross", "name": "sma-cross", "file": null, "params": "", "size": null,
        "symbols": ["AUTO:AAPL"], "resolution": "1d", "once": true,
        "risk": {"max_order_notional": "20000", "max_position_weight_pct": "50", "max_daily_loss": "5000",
                 "kill_switch_armed": false},
    }});
    std::fs::write(runs.join("1798149600000000000-1.jsonl"), start.to_string()).unwrap();
    let before = files(&home.data());
    let status = home.json(&["run", "--status"]);
    let s = &status["strategies"][0];
    assert_eq!(
        (&s["strategy"], &s["mode"]),
        (&json!("sma-cross"), &json!("once"))
    );
    assert_eq!(
        (&status["behind"], &s["behind"]),
        (&Value::Null, &Value::Null)
    );
    assert!(s["why_not_known"].as_str().unwrap().contains("no prices"));
    let text = home.run(&["run", "sma-cross", "--status"]);
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains("not known whether it is behind"), "{text}");
    let changed: Vec<_> = (files(&home.data()).into_iter())
        .filter(|(path, text)| before.get(path) != Some(text))
        .map(|(path, _)| path)
        .collect();
    assert!(changed.is_empty(), "{changed:?}");
}

/// The start of `run` ends at the first price it needs, as nothing may be downloaded. The warning comes before that.
#[test]
fn run_says_at_its_start_what_it_does_with_coins_and_shares() {
    let home = Home::new("coins");
    let basket = "name = 'mix'\nkind = 'rebalance'\nevery = 'month'\n[weights]\nAAPL = '20%'\n\"BTC-USD\" = '5%'\n";
    let picks = "name = 'picks'\nkind = 'rules'\nsize = '10%'\nmax_positions = 1\nentry = ['close > 1']\nexit = ['close < 1']\n";
    std::fs::write(home.0.join("basket.toml"), basket).unwrap();
    std::fs::write(home.0.join("picks.toml"), picks).unwrap();
    for (file, size, warning) in [
        ("./basket.toml", "1w", Some("this basket will never trade")),
        (
            "./picks.toml",
            "1d",
            Some("max_positions chooses between coins and shares"),
        ),
        ("./basket.toml", "1d", None),
    ] {
        let out = home.run(&[
            "run",
            file,
            "--symbols",
            "AAPL,BTC-USD",
            "--resolution",
            size,
        ]);
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && said.contains("AAPL"), "{said}");
        match warning {
            Some(warning) => assert!(said.contains(&format!("warning: {warning}")), "{said}"),
            None => assert!(!said.contains("coins"), "{said}"),
        }
    }
}
