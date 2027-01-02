//! `stockwise screen` of the real program. Offline, with made-up screens.

mod offline;

use offline::offline;
use rust_decimal::Decimal;
use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Output};
use stockwise_engine::screen_log::SCREEN_FORMAT;
use stockwise_engine::{ListKind, SavedRow, SavedScreen, ScreenLog, Status, resolve_strategy_spec};
use stockwise_types::Qty;

const RULE: &str =
    "name = \"growth\"\nkind = \"rebalance\"\nevery = \"month\"\nhold_if = [\"close > sma(50)\"]\n";

struct Folder(PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Folder {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-screens-program-{tag}-{}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(folder.join("data")).unwrap();
        std::fs::write(folder.join("growth.toml"), RULE).unwrap();
        Self(folder)
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
        offline(&mut command)
            .args(args)
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env("USERPROFILE", &self.0)
            .env("STOCKWISE_DATA_DIR", self.0.join("data"))
            .env_remove("CLICOLOR_FORCE")
            .env("NO_COLOR", "1");
        command.output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn save(&self, day: &str, chosen: &str) {
        let rule = self.0.join("growth.toml");
        let spec = resolve_strategy_spec(rule.to_str().unwrap(), Qty::new(Decimal::ONE)).unwrap();
        let (settings, settings_hash) = spec.signal_settings();
        let row = |symbol: &str| SavedRow {
            symbol: symbol.parse().unwrap(),
            kind: "listed".into(),
            status: if symbol == chosen {
                Status::Chosen
            } else {
                Status::Out
            },
            place: None,
            rank: None,
            why: "made up".into(),
            day: Some(day.parse().unwrap()),
            close: Some(Decimal::new(1005, 1)),
            official_close: Some(true),
            days_to_sell: Some(0.5),
            source: "yahoo".into(),
            change: None,
            figures: Vec::new(),
            parts: Vec::new(),
            extension_atr: None,
        };
        let log = ScreenLog::open(&self.0.join("data/screens.db")).unwrap();
        log.add(&SavedScreen {
            format: SCREEN_FORMAT,
            day: day.parse().unwrap(),
            made_at_ns: 1,
            list: "my-list.txt".into(),
            list_kind: ListKind::File,
            currency: "USD".parse().unwrap(),
            strategy: "growth".into(),
            settings,
            settings_hash,
            version: "0.9.0".into(),
            amount: None,
            top: None,
            keep: None,
            rows: vec![row("AAPL"), row("MSFT")],
        })
        .unwrap();
    }
}

#[test]
fn saved_screens_are_shown_in_every_format() {
    let folder = Folder::new("formats");
    assert!(
        folder
            .ok(&["screen", "list"])
            .contains("No screens are saved yet.")
    );
    folder.save("2026-03-04", "AAPL");
    folder.save("2026-03-05", "MSFT");
    let text = folder.ok(&["screen", "list"]);
    let first = "5 Mar 2026: growth chose 1 of 2 symbols from my-list.txt, USD\n  MSFT\n4 Mar 2026";
    assert!(text.starts_with(first), "{text}");
    let text = folder.ok(&["screen", "list", "--symbols", "aapl"]);
    assert!(
        text.contains("  AAPL  not chosen: made up") && text.contains("  AAPL  chosen: made up"),
        "{text}"
    );

    let json = folder.ok(&[
        "--json",
        "screen",
        "list",
        "--strategy",
        "growth.toml",
        "--symbols",
        "AAPL",
    ]);
    let json: Value = serde_json::from_str(&json).unwrap();
    let newest = &json["screens"][0];
    assert_eq!(
        (&newest["format"], &newest["day"]),
        (&1.into(), &"2026-03-05".into())
    );
    assert_eq!(newest["rows"].as_array().unwrap().len(), 1);
    assert_eq!(newest["rows"][0]["status"], "out");
    assert_eq!(newest["rows"][0]["close"], "100.5");
    assert_eq!(folder.ok(&["--csv", "screen", "list"]).lines().count(), 5);

    // A changed setting is another rule.
    std::fs::write(folder.0.join("growth.toml"), RULE.replace("50", "51")).unwrap();
    let json = folder.ok(&["--json", "screen", "list", "--strategy", "growth.toml"]);
    assert_eq!(
        serde_json::from_str::<Value>(&json).unwrap()["screens"],
        Value::Array(vec![])
    );
}

#[test]
fn a_screen_without_any_price_fails_and_says_why() {
    let folder = Folder::new("offline");
    let out = folder.run(&["screen", "check", "growth.toml", "--symbols", "AAPL,MSFT"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let (said, err) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(
        said.contains("2 without an answer") && said.contains("could not be loaded"),
        "{said}"
    );
    assert!(err.contains("no symbol has an answer"), "{err}");
}

#[test]
fn a_rule_that_is_no_basket_is_refused_before_any_download() {
    let folder = Folder::new("refused");
    for (rule, why) in [
        ("sma-cross", "needs a basket file"),
        ("growth.toml", "compares money with a plain number"),
    ] {
        std::fs::write(folder.0.join("growth.toml"), RULE.replace("sma(50)", "100")).unwrap();
        let out = folder.run(&[
            "--json",
            "screen",
            "check",
            rule,
            "--symbols",
            "AAPL,INFY.NS",
        ]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains(why) && err.contains("\"invalid_input\""),
            "{err}"
        );
    }
}

#[test]
fn holdings_leave_no_trace_among_the_saved_screens() {
    let folder = Folder::new("holdings");
    let lot = "[[lots]]\nsymbol = \"AAPL\"\nqty = \"10\"\nunit_cost = \"180\"\n";
    std::fs::write(folder.0.join("stockwise.toml"), lot).unwrap();
    let out = folder.run(&["screen", "check", "growth.toml", "--holdings"]);
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        said.contains("AAPL") && said.contains("holdings are never saved"),
        "{out:?}"
    );
    // A score compares symbols, which holdings do not need.
    let scored = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/examples/strategies/screen_score.toml"
    );
    let out = folder.run(&["screen", "check", scored, "--holdings"]);
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(said.contains("holdings are never saved"), "{out:?}");
    assert!(!folder.0.join("data/screens.db").exists());
}
