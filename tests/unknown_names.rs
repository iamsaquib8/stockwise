//! What each command says about a name that it does not know. Offline: the known names come from the
//! built-in tables, and a search fails at once because its proxy does not exist.
#![cfg(unix)]

mod offline;

use offline::offline;
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Exit code and stderr. Its input stays open and silent, so a command that asks something hangs.
fn run(name: &str, args: &[&str]) -> (Option<i32>, String) {
    let home =
        std::env::temp_dir().join(format!("stockwise-unknown-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
    let mut child = offline(&mut command)
        .args(args)
        .current_dir(&home)
        .env("HOME", &home)
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _open = child.stdin.take();
    let began = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if began.elapsed() > Duration::from_secs(30) {
            child.kill().unwrap();
            panic!("{args:?} waits for something");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut err = String::new();
    child.stderr.unwrap().read_to_string(&mut err).unwrap();
    std::fs::remove_dir_all(&home).unwrap();
    (status.code(), err)
}

fn refused(name: &str, args: &[&str], want: &[&str]) {
    let (code, err) = run(name, args);
    assert_eq!(code, Some(1), "{args:?}: {err}");
    for want in want {
        assert!(err.contains(want), "{args:?} without {want:?}: {err}");
    }
    assert!(!err.contains("Type a number"), "{args:?}: {err}");
}

const HDFC: &str = "(did you mean HDFCBANK.NS, HDFCLIFE.NS, HDFCAMC.NS?)";
const RELIANCE: &str = "(did you mean RELIANCE.NS, RPOWER.NS, RS?)";
const FAILED: &str = "The search for similar names got no usable answer";

#[test]
fn backtest_names_the_matches() {
    let args = [
        "backtest",
        "sma-cross",
        "--source",
        "nse",
        "--symbols",
        "HDFC",
    ];
    refused("backtest", &args, &[HDFC, "is not in the NSE files"]);
    let json = [&["--json"][..], &args].concat();
    refused("backtest-json", &json, &[HDFC, "\"invalid_input\""]);
    let csv = [&["--csv"][..], &args].concat();
    refused("backtest-csv", &csv, &[HDFC]);
}

#[test]
fn an_unknown_name_among_others_is_not_called_another_currency() {
    let args = ["backtest", "sma-cross", "--symbols", "INFY.NS,RELIANCE"];
    refused("backtest-two", &args, &[RELIANCE, "`RELIANCE`"]);
    // Both are known here, so the reason stays.
    let (_, err) = run(
        "backtest-mix",
        &["backtest", "sma-cross", "--symbols", "INFY.NS,AAPL"],
    );
    assert!(err.starts_with("Error: cannot mix"), "{err}");
}

#[test]
fn vault_pull_names_the_matches() {
    let args = ["vault", "pull", "HDFC", "--source", "nse"];
    refused("pull", &args, &[HDFC, "is not in the NSE files"]);
}

#[test]
fn run_names_the_matches() {
    let args = ["run", "sma-cross", "--symbols", "RELIANCE"];
    refused("run", &args, &[RELIANCE, "quote currency"]);
}

#[test]
fn an_order_is_refused_and_a_failed_search_keeps_the_reason() {
    let args = ["order", "buy", "SUZLON", "1", "--limit", "5"];
    refused("order", &args, &["`SUZLON`", FAILED, "quote currency"]);
    let dry_run = [&args[..], &["--dry-run"]].concat();
    refused("order-dry", &dry_run, &["`SUZLON`", FAILED]);
}

#[test]
fn a_name_with_spaces_is_searched_in_every_command() {
    for (place, args) in [
        ("watch", &["watch", "Zee Entertainment"][..]),
        (
            "backtest",
            &["backtest", "sma-cross", "--symbols", "Zee Entertainment"],
        ),
        (
            "run",
            &["run", "sma-cross", "--symbols", "Zee Entertainment"],
        ),
        ("pull", &["vault", "pull", "Zee Entertainment"]),
        ("order", &["order", "buy", "Zee Entertainment", "1"]),
        (
            "json",
            &["--json", "order", "sell", "Zee Entertainment", "1"],
        ),
    ] {
        let want = ["`Zee Entertainment` is not a ticker", FAILED];
        refused(&format!("spaces-{place}"), args, &want);
    }
}

#[test]
fn commands_for_saved_prices_search_nothing() {
    for (command, args) in [
        ("export", &["vault", "export", "Zee Entertainment"][..]),
        (
            "verify",
            &["vault", "verify", "--symbol", "Zee Entertainment"],
        ),
    ] {
        let (code, err) = run(command, args);
        assert_eq!(code, Some(1), "{command}: {err}");
        assert!(
            err.contains("not a name StockWise knows"),
            "{command}: {err}"
        );
        assert!(!err.contains("search"), "{command}: {err}");
    }
}
