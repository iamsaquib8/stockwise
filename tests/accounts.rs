//! Paper accounts of their own, `--account NAME`, as a program. Offline.
#![cfg(unix)]

mod offline;

use offline::offline;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use stockwise_engine::PaperBackplane;
use stockwise_types::Currency;

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Home {
    /// With an account of an earlier format, as the usual one.
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-named-accounts-{tag}-{}", std::process::id());
        let home = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("data")).unwrap();
        let db = rusqlite::Connection::open(home.join("data/paper.db")).unwrap();
        db.execute_batch(include_str!(
            "../crates/stockwise-engine/tests/fixtures/paper_format_5.sql"
        ))
        .unwrap();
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
            .output()
            .unwrap()
    }

    fn text(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let args: Vec<&str> = ["--json"].iter().chain(args).copied().collect();
        serde_json::from_str(&self.text(&args)).unwrap()
    }

    fn error(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(!out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stderr).unwrap()
    }

    /// The answers of the AI server to `requests`, the one to `initialize` first.
    fn ask(&self, args: &[&str], requests: &[(&str, Value)]) -> Vec<Value> {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
        let mut server = offline(&mut command)
            .args(args)
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env("STOCKWISE_DATA_DIR", self.data())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = server.stdin.take().unwrap();
        let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
        let client = json!({
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": { "name": "test", "version": "0" },
        });
        let mut answers = Vec::new();
        for (method, params) in [("initialize", client)].iter().chain(requests) {
            let id = answers.len();
            let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
            writeln!(input, "{request}").unwrap();
            let answer: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
            assert_eq!(answer["id"], id, "{answer:#}");
            answers.push(answer["result"].clone());
            if id == 0 {
                let ready = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
                writeln!(input, "{ready}").unwrap();
            }
        }
        drop(input);
        server.wait().unwrap();
        answers
    }

    /// Every file and what is in it, without the helper files of an open database.
    fn files(&self, folder: &str) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(folder: &Path, into: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in std::fs::read_dir(folder).into_iter().flatten() {
                let path = entry.unwrap().path();
                let helper = path
                    .extension()
                    .is_some_and(|e| e == "db-wal" || e == "db-shm");
                if path.is_dir() {
                    walk(&path, into);
                } else if !helper {
                    into.insert(path.clone(), std::fs::read(&path).unwrap());
                }
            }
        }
        let mut files = BTreeMap::new();
        walk(&self.0.join(folder), &mut files);
        files
    }

    fn settings(&self, text: &str) {
        std::fs::write(self.data().join("config.toml"), text).unwrap();
    }
}

#[test]
fn a_new_account_is_apart_from_the_usual_one() {
    let home = Home::new("apart");
    let usual = home.text(&["order", "positions"]);
    let before = home.files("data");
    home.settings(
        "currency = \"INR\"\n[paper]\ncash = { INR = \"500000\" }\n[accounts.trend]\ncash = { INR = \"200000\" }\n",
    );
    let made = home.text(&["order", "account", "new", "trend"]);
    assert!(made.contains("begins with 200000 INR"), "{made}");
    assert!(made.contains("losses of several accounts add up"), "{made}");
    home.text(&["order", "account", "new", "value"]);

    let shown = home.json(&["order", "positions", "--account", "trend"]);
    assert_eq!(shown["cash"][0]["amount"], "200000", "{shown:#}");
    assert_eq!(shown["paper_positions"], json!([]), "{shown:#}");
    let shown = home.json(&["--account", "value", "order", "positions"]);
    assert_eq!(shown["cash"][0]["amount"], "500000", "{shown:#}");

    // The usual account is as it was, and says now which one it is.
    for (path, bytes) in before {
        assert!(std::fs::read(&path).unwrap() == bytes, "{}", path.display());
    }
    let now = home.text(&["order", "positions"]);
    assert_eq!(now, format!("Paper account: usual\n{usual}"));
    assert_eq!(
        home.text(&["order", "positions", "--account", "usual"]),
        now
    );
    let folder = home.json(&["folder"]);
    let trend = home.data().join("accounts/trend/paper.db");
    assert_eq!(folder["accounts"]["trend"], trend.to_str().unwrap());
    assert!(home.text(&["folder"]).contains("More paper accounts"));
}

#[test]
fn a_mistyped_name_makes_no_account_anywhere() {
    let home = Home::new("mistyped");
    home.text(&["order", "account", "new", "trend"]);
    let before = home.files("data");
    for args in [
        &["run", "sma-cross", "--symbols", "AAPL", "--once"][..],
        &["run", "sma-cross", "--symbols", "AAPL"],
        &["run", "--status"],
        &["order", "buy", "AAPL", "1"],
        &["order", "status"],
        &["order", "trades"],
        &["compare", "sma-cross"],
        &["pause", "sma-cross"],
        &["report"],
        &["dashboard", "--no-open"],
        &["watch", "--portfolio", "--paper"],
        &["mcp"],
    ] {
        let mut args = args.to_vec();
        args.extend(["--account", "trand"]);
        let why = home.error(&args);
        assert!(why.contains("no account `trand`"), "{args:?}: {why}");
        assert!(why.contains("usual, trend"), "{args:?}: {why}");
    }
    let why = home.error(&["backtest", "sma-cross", "--account", "trend"]);
    assert!(why.contains("commands that use one paper account"), "{why}");
    assert!(
        home.error(&["order", "account", "new", "trend"])
            .contains("already")
    );
    assert!(
        home.error(&["order", "account", "new", "My Trend"])
            .contains("lower case")
    );
    assert!(before == home.files("data"));
}

/// As `run` notes its start.
fn started(folder: &Path, strategy: &str, symbol: &str) {
    let start = json!({ "start": {
        "started_ns": 1, "strategy": strategy, "name": strategy, "file": null, "params": "fast=10 slow=30",
        "size": null, "symbols": [symbol], "resolution": "1d", "risk": {
            "max_order_notional": "100000", "max_position_weight_pct": "25", "max_daily_loss": "5000",
            "kill_switch_armed": false,
        },
    } });
    let history = folder.join("run-history");
    std::fs::create_dir_all(&history).unwrap();
    std::fs::write(history.join("1-1.jsonl"), format!("{start}\n")).unwrap();
}

#[test]
fn a_pause_belongs_to_one_account() {
    let home = Home::new("pause");
    home.text(&["order", "account", "new", "trend"]);
    started(&home.data(), "sma-cross", "AUTO:AAPL");
    started(
        &home.data().join("accounts/trend"),
        "sma-cross",
        "AUTO:AAPL",
    );
    let said = home.text(&["pause", "sma-cross", "--account", "trend"]);
    assert!(said.starts_with("Paper account: trend\n"), "{said}");
    assert!(home.data().join("accounts/trend/paused.json").exists());
    assert!(!home.data().join("paused.json").exists());
    let said = home.text(&["resume", "sma-cross"]);
    assert!(said.contains("not paused"), "{said}");
}

/// Views of several accounts say which one, and nothing changes while there is only the usual one.
#[test]
fn trades_status_and_report_name_the_account() {
    let home = Home::new("views");
    // Brings the account to the format of now.
    home.text(&["order", "positions"]);
    let alone = home.json(&["order", "trades"]);
    assert_eq!(alone["account"], Value::Null, "{alone:#}");
    let report = home.json(&["report", "--month", "2026-11"]);
    assert_eq!(report["paper"][0]["account"], Value::Null, "{report:#}");

    home.text(&["order", "account", "new", "trend"]);
    started(
        &home.data().join("accounts/trend"),
        "sma-cross",
        "AUTO:AAPL",
    );
    let trades = home.json(&["order", "trades"]);
    assert_eq!(trades["account"], "usual");
    assert_eq!(trades["trades"], alone["trades"]);
    let trades = home.json(&["order", "trades", "--account", "trend"]);
    assert_eq!(trades["account"], "trend");
    assert_eq!(trades["trades"], json!([]));
    let status = home.json(&["run", "--status"]);
    assert_eq!(status["strategies"][0]["account"], "trend", "{status:#}");
    let status = home.json(&["run", "--status", "--account", "usual"]);
    assert_eq!(status["strategies"], json!([]), "{status:#}");
    let report = home.json(&["report", "--month", "2026-11"]);
    assert_eq!(report["paper"][0]["account"], "trend", "{report:#}");
    let why = home.error(&["compare", "sma-cross"]);
    assert!(why.contains("--account trend"), "{why}");
}

/// The person who starts the AI server chooses the account. The app hears its name and cannot reach another.
#[test]
fn an_ai_app_has_the_account_that_the_user_gave_it() {
    let home = Home::new("ai");
    home.settings(
        "currency = \"INR\"\n[practice_orders]\nalpaca = true\n[accounts.trend]\ncash = { INR = \"200000\" }\n",
    );
    let positions = json!({ "name": "get_paper_positions", "arguments": {} });
    let saved = json!({ "uri": "stockwise://paper/positions" });
    let questions = [
        ("tools/list", json!({})),
        ("tools/call", positions.clone()),
        ("resources/read", saved),
        (
            "tools/call",
            json!({ "name": "get_paper_positions", "arguments": { "account": "usual" } }),
        ),
    ];
    let said = |answer: &Value| -> Value {
        let text = answer["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap_or_else(|_| json!(text))
    };
    // With one account nothing is named, and the practice account is offered.
    let answers = home.ask(&["mcp"], &questions);
    assert!(
        !answers[0]["instructions"]
            .as_str()
            .unwrap()
            .contains("several paper accounts")
    );
    assert!(answers[1].to_string().contains("stage_practice_order"));
    assert_eq!(said(&answers[2]).get("account"), None);

    home.text(&["order", "account", "new", "trend"]);
    home.text(&["order", "positions", "--account", "trend"]);
    for args in [
        &["mcp", "--account", "trend"][..],
        &["mcp", "--read-only", "--account", "trend"],
    ] {
        let answers = home.ask(args, &questions);
        let told = answers[0]["instructions"].as_str().unwrap();
        assert!(told.contains("the one named `trend`"), "{told}");
        assert!(!answers[1].to_string().contains("stage_practice_order"));
        let own = said(&answers[2]);
        assert_eq!(own["account"], "trend", "{own:#}");
        assert_eq!(own["cash_balances"][0]["amount"], "200000", "{own:#}");
        assert_eq!(own["positions"], json!([]), "{own:#}");
        let read = answers[3]["contents"][0]["text"].as_str().unwrap();
        let read: Value = serde_json::from_str(read).unwrap();
        assert_eq!(read["account"], "trend", "{read:#}");
        assert_eq!(answers[4]["isError"], true, "{:#}", answers[4]);
    }
    let answers = home.ask(&["mcp"], &[("tools/call", positions)]);
    assert_eq!(said(&answers[1])["account"], "usual");
}

#[test]
fn a_copy_of_the_data_has_every_account() {
    let home = Home::new("copy");
    home.text(&["order", "account", "new", "trend"]);
    let trend = home.data().join("accounts/trend");
    let mut paper = PaperBackplane::open(&trend.join("paper.db")).unwrap();
    paper.begin_currency(Currency::USD).unwrap();
    for file in [
        "run-days/s.json",
        "run-history/1-1.jsonl",
        "paused.json",
        "best-days.json",
    ] {
        let file = trend.join(file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "{}").unwrap();
    }
    // Still open in another program.
    let said = home.text(&["folder", "copy", "copy"]);
    assert!(said.contains("paper accounts (2 accounts)"), "{said}");
    drop(paper);
    let copy = home.0.join("copy");
    let copy = copy.to_str().unwrap();
    for file in [
        "run-days/s.json",
        "run-history/1-1.jsonl",
        "paused.json",
        "best-days.json",
    ] {
        assert!(
            home.0.join("copy/accounts/trend").join(file).exists(),
            "{file}"
        );
    }
    for account in ["usual", "trend"] {
        let args = ["order", "positions", "--account", account];
        let there: Vec<&str> = ["--data-dir", copy].iter().chain(&args).copied().collect();
        assert_eq!(home.text(&there), home.text(&args), "{account}");
    }
}
