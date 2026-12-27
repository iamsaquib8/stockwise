//! `backtest` with rules that look at a symbol it does not trade. The real program with saved prices.
//! Offline.
#![cfg(unix)]

mod offline;

use offline::offline;
use rust_decimal::Decimal;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use stockwise_types::{Bar, InstrumentId, Price};
use stockwise_vault::{SegmentKind, Vault};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
const HOUR_NS: i64 = 3_600 * 1_000_000_000;
/// 2023-01-01.
const FIRST_DAY: i64 = 19_358;
const DAYS: i64 = 300;

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Home {
    fn new(tag: &str) -> Self {
        let home = format!("stockwise-other-{tag}-{}", std::process::id());
        let home = std::env::temp_dir().join(home);
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        Self(home)
    }

    /// Save a daily bar from `open` to `end` o'clock UTC for each day from `first` on, and say that the
    /// venue has no others.
    fn save(&self, symbol: &str, (open, end): (i64, i64), first: i64, close: impl Fn(i64) -> i64) {
        let data = if cfg!(target_os = "macos") {
            "Library/Application Support"
        } else {
            ".local/share"
        };
        let vault = Vault::open(&self.0.join(data).join("stockwise/vault")).unwrap();
        let id: InstrumentId = symbol.parse().unwrap();
        let bars: Vec<Bar> = (first..DAYS)
            .map(|day| {
                let price = Price::try_new(Decimal::from(close(day))).unwrap();
                Bar {
                    instrument: id.clone(),
                    open_ts_ns: (FIRST_DAY + day) * DAY_NS + open * HOUR_NS,
                    close_ts_ns: (FIRST_DAY + day) * DAY_NS + end * HOUR_NS - 1,
                    open: price,
                    high: price,
                    low: price,
                    close: price,
                    volume: Decimal::ONE_THOUSAND,
                }
            })
            .collect();
        let kind = SegmentKind::Bars1d;
        let all = ((FIRST_DAY - 2_000) * DAY_NS, (FIRST_DAY + DAYS) * DAY_NS);
        vault.write_bars(&id, kind, &bars).unwrap();
        vault.add_coverage(&id, kind, all.0, all.1).unwrap();
        vault.replace_dividends(&id, kind, all, &[], all).unwrap();
    }

    fn backtest(&self, rules: &str) -> Result<Value, String> {
        self.backtest_with(rules, &[])
    }

    fn backtest_with(&self, rules: &str, more: &[&str]) -> Result<Value, String> {
        let file = Path::new("follow.toml");
        let text = format!("name = 'follow'\nkind = 'rules'\norder_qty = '1'\n{rules}");
        std::fs::write(self.0.join(file), text).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
        // Nothing may be downloaded.
        let out = offline(&mut command)
            .args(["--json", "backtest"])
            .arg(file)
            .args(["--symbols", "INFY.NS"])
            .args(["--from", "2023-04-11", "--to", "2023-10-20"])
            .args(more)
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env_remove("STOCKWISE_DATA_DIR")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .output()
            .unwrap();
        if out.status.success() {
            Ok(serde_json::from_slice(&out.stdout).unwrap())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).into())
        }
    }
}

/// Day of each fill, counted like the prices.
fn days(result: &Value) -> Vec<i64> {
    let fills = result["result"]["fills"].as_array().unwrap().iter();
    fills
        .map(|f| f["ts_ns"].as_i64().unwrap() / DAY_NS - FIRST_DAY)
        .collect()
}

/// 100, but 150 from day 200 to day 219.
fn hill(day: i64) -> i64 {
    if (200..220).contains(&day) { 150 } else { 100 }
}

#[test]
fn a_share_is_bought_by_the_last_finished_bar_of_another_symbol() {
    let home = Home::new("signal");
    home.save("INFY.NS", (4, 10), 0, |_| 1_000);
    home.save("^NSEI", (4, 10), 0, hill);
    home.save("^GSPC", (14, 21), 0, hill);
    let rules = |other: &str| {
        format!("entry = ['close of {other} > 120']\nexit = ['close of {other} < 120']")
    };
    // The Nifty closes with the share: decided on day 200 and filled at the next open.
    let nifty = home.backtest(&rules("^NSEI")).unwrap();
    assert_eq!(days(&nifty), [201, 221]);
    assert_eq!(nifty["symbol"], "AUTO:INFY.NS");
    assert_eq!(nifty["warnings"].as_array().unwrap().len(), 0, "{nifty}");
    // New York's day 200 ends after Mumbai's, so Mumbai learns of it a day later.
    let sp500 = home.backtest(&rules("^GSPC")).unwrap();
    assert_eq!(days(&sp500), [202, 222]);
    assert_eq!(nifty["bars"], sp500["bars"]);
}

#[test]
fn own_prices_with_dates_only_do_not_see_a_later_close() {
    let home = Home::new("dates");
    home.save("^GSPC", (14, 21), 0, hill);
    let mut csv = String::from("date,open,high,low,close,volume\n");
    for day in 0..DAYS {
        let date = chrono::DateTime::from_timestamp_nanos((FIRST_DAY + day) * DAY_NS);
        csv.push_str(&format!(
            "{},1000,1000,1000,1000,1000\n",
            date.format("%Y-%m-%d")
        ));
    }
    std::fs::write(home.0.join("mine.csv"), csv).unwrap();
    let mut import = Command::new(env!("CARGO_BIN_EXE_stockwise"));
    let out = offline(&mut import)
        .args(["vault", "import", "INFY.NS", "mine.csv"])
        .args(["--split-adjusted", "yes"])
        .current_dir(&home.0)
        .env("HOME", &home.0)
        .env_remove("STOCKWISE_DATA_DIR")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let rules = "entry = ['close of ^GSPC > 120']\nexit = ['close of ^GSPC < 120']";
    // New York's day 200 ends after Mumbai's, so Mumbai learns of it a day later.
    let own = home.backtest_with(rules, &["--own-prices"]).unwrap();
    assert_eq!(days(&own), [202, 222]);
}

#[test]
fn the_other_symbol_gets_ready_before_the_test_and_missing_bars_are_named() {
    let rules = "entry = ['close of ^NSEI > sma(50) of ^NSEI - 1']\nexit = ['close < 1']";
    let ready = Home::new("ready");
    ready.save("INFY.NS", (4, 10), 0, |_| 1_000);
    ready.save("^NSEI", (4, 10), 0, |_| 100);
    // 11 April is day 100, so the first day of the test already gives a signal.
    let result = ready.backtest(rules).unwrap();
    assert_eq!(days(&result), [101]);

    let late = Home::new("late");
    late.save("INFY.NS", (4, 10), 0, |_| 1_000);
    late.save("^NSEI", (4, 10), 90, |_| 100);
    let result = late.backtest(rules).unwrap();
    // The fiftieth bar is that of day 139.
    assert_eq!(days(&result), [140]);
    let warning = result["warnings"][0].as_str().unwrap();
    assert!(
        warning.contains("need 50 bars of ^NSEI and it has 10"),
        "{warning}"
    );

    let none = Home::new("none");
    none.save("INFY.NS", (4, 10), 0, |_| 1_000);
    let error = none.backtest(rules).unwrap_err();
    assert!(
        error.contains("no prices for ^NSEI, which the rules look at"),
        "{error}"
    );
}
