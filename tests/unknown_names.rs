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
    run_after(name, &[], args)
}

/// [`run`] after another command in the same home, which has prices in `own.csv`.
fn run_after(name: &str, setup: &[&str], args: &[&str]) -> (Option<i32>, String) {
    let home =
        std::env::temp_dir().join(format!("stockwise-unknown-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    if !setup.is_empty() {
        let rows = (1..=9).map(|day| format!("2024-01-0{day},10,10,10,10,1\n"));
        let csv = format!(
            "date,open,high,low,close,volume\n{}",
            rows.collect::<String>()
        );
        std::fs::write(home.join("own.csv"), csv).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
        let done = offline(&mut command)
            .args(setup)
            .current_dir(&home)
            .env("HOME", &home)
            .env_remove("STOCKWISE_DATA_DIR")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .output()
            .unwrap();
        assert!(done.status.success(), "{done:?}");
    }
    let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
    let mut child = offline(&mut command)
        .args(args)
        .current_dir(&home)
        .env("HOME", &home)
        .env_remove("STOCKWISE_DATA_DIR")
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
    // Only the exchanges' own files know which names they do not have. While they are off, the tests
    // below search from a command without them.
    if !stockwise_venues::feeds::bhavcopy::ENABLED {
        return;
    }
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
    if !stockwise_venues::feeds::bhavcopy::ENABLED {
        return;
    }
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

/// With `--own-prices` only what the user loaded counts.
#[test]
fn a_backtest_on_own_prices_searches_nothing_and_names_only_loaded_shares() {
    let test = |name: &str, symbols: &str, setup: &[&str]| {
        let args = [
            "backtest",
            "sma-cross",
            "--own-prices",
            "--symbols",
            symbols,
        ];
        let (code, err) = run_after(&format!("own-{name}"), setup, &args);
        assert_eq!(code, Some(1), "{symbols}: {err}");
        assert!(!err.contains("search"), "{symbols}: {err}");
        err
    };
    for (name, symbols) in [
        ("ambiguous", "HDFC"),
        ("listed", "INFY"),
        ("spaces", "Tata Motors"),
        ("unknown", "Zee Entertainment"),
        ("word", "SUZLON"),
        ("mixed", "INFY.NS,SUZLON"),
    ] {
        let err = test(name, symbols, &[]);
        assert!(!err.contains("did you mean"), "{symbols}: {err}");
        assert!(!err.contains("TMPV.NS"), "{symbols}: {err}");
        assert!(err.contains("your own"), "{symbols}: {err}");
    }
    let import = [
        "vault",
        "import",
        "HDFCLIFE.NS",
        "own.csv",
        "--split-adjusted",
        "yes",
    ];
    let err = test("loaded", "HDFC", &import);
    assert!(err.contains("(did you mean HDFCLIFE.NS?)"), "{err}");
}
