//! `backtest` given two names of one share is the backtest of one share. Offline.
#![cfg(unix)]

mod offline;

use offline::offline;
use rust_decimal::Decimal;
use serde_json::Value;
use std::path::Path;
use std::process::Command;
use stockwise_types::{Bar, InstrumentId, Price};
use stockwise_vault::{SegmentKind, Vault};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
/// 2023-01-01.
const FIRST_DAY: i64 = 19_358;

fn save_history(home: &Path) {
    let data = if cfg!(target_os = "macos") {
        "Library/Application Support"
    } else {
        ".local/share"
    };
    let vault = Vault::open(&home.join(data).join("stockwise/vault")).unwrap();
    let id: InstrumentId = "INFY.NS".parse().unwrap();
    let price = |v: i64| Price::try_new(Decimal::from(v)).unwrap();
    let bars: Vec<Bar> = (0..360)
        .map(|day| {
            // Up and down over 60 days, so that the averages cross.
            let close = 1000 + 8 * (day % 60 - 30_i64).abs();
            Bar {
                instrument: id.clone(),
                open_ts_ns: (FIRST_DAY + day) * DAY_NS,
                close_ts_ns: (FIRST_DAY + day + 1) * DAY_NS - 1,
                open: price(close),
                high: price(close + 5),
                low: price(close - 5),
                close: price(close),
                volume: Decimal::ONE_THOUSAND,
            }
        })
        .collect();
    let kind = SegmentKind::Bars1d;
    let all = (FIRST_DAY * DAY_NS, (FIRST_DAY + 365) * DAY_NS);
    vault.write_bars(&id, kind, &bars).unwrap();
    vault.add_coverage(&id, kind, all.0, all.1).unwrap();
    vault.replace_dividends(&id, kind, all, &[], all).unwrap();
}

fn backtest(home: &Path, symbols: &str) -> Value {
    let strategy = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/strategies/sma.toml");
    let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
    // Nothing may be downloaded.
    let out = offline(&mut command)
        .args(["--json", "backtest"])
        .arg(strategy)
        .args([
            "--symbols",
            symbols,
            "--from",
            "2023-01-01",
            "--to",
            "2023-12-20",
        ])
        .current_dir(home)
        .env("HOME", home)
        .env_remove("STOCKWISE_DATA_DIR")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{symbols}: {err}");
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn a_backtest_of_two_names_of_a_share_is_that_of_one() {
    let home = std::env::temp_dir().join(format!("stockwise-names-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    save_history(&home);
    let one = backtest(&home, "INFY.NS");
    assert_eq!(one["bars"], 354);
    let fills = one["result"]["fills"].as_array().unwrap().len();
    assert!(fills > 3, "{one}");
    for both in ["INFY.NS,NSE:INFY", "INFY.NS,YAHOO:INFY.NS,INFY.NS"] {
        assert_eq!(backtest(&home, both), one, "{both}");
    }
    let other = backtest(&home, "NSE:INFY,INFY.NS");
    assert_eq!(other["bars"], one["bars"]);
    assert_eq!(
        other["result"]["final_equity"],
        one["result"]["final_equity"]
    );
    std::fs::remove_dir_all(&home).unwrap();
}
