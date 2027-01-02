//! The log of finished backtests: what each one adds, what a later one counts, and `stockwise tested`.
//! The real program with saved prices. Offline.
#![cfg(unix)]

mod offline;

use offline::offline;
use rust_decimal::Decimal;
use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Output};
use stockwise_types::{Bar, InstrumentId, Price};
use stockwise_vault::{SegmentKind, Vault};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
/// 2023-01-01.
const FIRST_DAY: i64 = 19_358;
const DAYS: i64 = 700;
const YEAR: (&str, &str) = ("2023-10-01", "2024-11-20");

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Home {
    fn new(tag: &str) -> Self {
        let home =
            std::env::temp_dir().join(format!("stockwise-tested-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let home = Self(home);
        let vault = Vault::open(&home.data().join("vault")).unwrap();
        for (n, symbol) in (0..).zip(["AAPL", "MSFT", "^GSPC", "^SP500TR"]) {
            let id: InstrumentId = symbol.parse().unwrap();
            let price = |v: i64| Price::try_new(Decimal::new(v, 1)).unwrap();
            let bar = |day: i64| {
                let length = 60 + 10 * n;
                let close =
                    1_000 + 8 * (day % length - length / 2).abs() + day / 3 + day * day % 23;
                Bar {
                    instrument: id.clone(),
                    open_ts_ns: (FIRST_DAY + day) * DAY_NS,
                    close_ts_ns: (FIRST_DAY + day + 1) * DAY_NS - 1,
                    open: price(close - 2),
                    high: price(close + 5),
                    low: price(close - 5),
                    close: price(close),
                    volume: Decimal::from(100_000),
                }
            };
            let kind = SegmentKind::Bars1d;
            let all = (FIRST_DAY * DAY_NS, (FIRST_DAY + DAYS) * DAY_NS);
            let bars: Vec<Bar> = (0..DAYS).map(bar).collect();
            vault.write_bars(&id, kind, &bars).unwrap();
            vault.add_coverage(&id, kind, all.0, all.1).unwrap();
            vault.replace_dividends(&id, kind, all, &[], all).unwrap();
        }
        home
    }

    fn data(&self) -> PathBuf {
        self.0.join("data")
    }

    fn log(&self) -> PathBuf {
        self.data().join("tested.jsonl")
    }

    /// An average crossing, saved as `own.toml`, which a person changes from evening to evening.
    fn rule(&self, fast: u32) -> &'static str {
        let text =
            format!("name = 'own'\nkind = 'sma_cross'\nsize = '20%'\nfast = {fast}\nslow = 40\n");
        std::fs::write(self.0.join("own.toml"), text).unwrap();
        "own.toml"
    }

    fn output(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
        command
            .args(args)
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env("STOCKWISE_DATA_DIR", self.data())
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME");
        // Nothing may be downloaded.
        offline(&mut command);
        command.output().unwrap()
    }

    fn run(&self, args: &[&str]) -> String {
        let out = self.output(args);
        let errors = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {errors}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn backtest(&self, (from, to): (&str, &str), symbols: &str, args: &[&str]) -> Value {
        let fixed = [
            "--json",
            "backtest",
            "--symbols",
            symbols,
            "--from",
            from,
            "--to",
            to,
        ];
        serde_json::from_str(&self.run(&[&fixed[..], args].concat())).unwrap()
    }

    fn tested(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.run(&[&["--json", "tested"], args].concat())).unwrap()
    }
}

#[test]
fn a_new_backtest_counts_the_other_settings_tested_before() {
    let home = Home::new("count");
    let first = home.backtest(YEAR, "AAPL", &[home.rule(5)]);
    let before = &first["tested_before"];
    assert_eq!(
        (&before["settings"], &before["tries"]),
        (&0.into(), &1.into())
    );
    assert_eq!(before["deflated_sharpe"], first["result"]["dsr"]);
    assert_eq!(before["note"], "Tests made elsewhere are not known.");

    // The same settings again are no other try.
    let again = home.backtest(YEAR, "AAPL", &[home.rule(5)]);
    assert_eq!(again["tested_before"], first["tested_before"]);
    let second = home.backtest(YEAR, "AAPL", &[home.rule(8)]);
    assert_eq!(second["tested_before"]["settings"], 1);
    let third = home.backtest(YEAR, "AAPL", &[home.rule(12)]);
    assert_eq!(third["tested_before"]["settings"], 2);
    let sure = third["tested_before"]["deflated_sharpe"].as_f64().unwrap();
    assert!(sure < third["result"]["dsr"].as_f64().unwrap(), "{sure}");

    // Another share, and days that no other test had, begin at none.
    let other = home.backtest(YEAR, "MSFT", &["own.toml"]);
    assert_eq!(other["tested_before"]["settings"], 0);
    let early = home.backtest(("2023-04-01", "2023-09-30"), "AAPL", &["breakout"]);
    assert_eq!(early["tested_before"]["settings"], 0);

    // Several strategies count together, and each is a test for later.
    let both = home.backtest(YEAR, "AAPL", &["breakout", "rsi-reversion"]);
    assert_eq!(both["tested_before"]["settings"], 3);
    assert_eq!(both["tested_before"]["tries"], 5);
    assert!(both["strategies"][0].get("tested_before").is_none());
    let last = home.backtest(YEAR, "AAPL", &["own.toml"]);
    assert_eq!(last["tested_before"]["settings"], 4);
}

#[test]
fn the_reports_say_how_much_was_tested_before() {
    let home = Home::new("text");
    let args = |file| {
        [
            "backtest",
            file,
            "--symbols",
            "AAPL",
            "--from",
            YEAR.0,
            "--to",
            YEAR.1,
        ]
    };
    let flat = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let first = home.run(&args(home.rule(5)));
    assert!(!first.contains("Tested before"), "{first}");
    let text = home.run(&[&args(home.rule(8))[..], &["--report", "page.html"]].concat());
    let says = "1 other setting on the same symbols and an overlapping period. Counting all 2 tries, \
                the deflated Sharpe is ";
    assert!(
        flat(&text).contains(&format!("Tested before: {says}")),
        "{text}"
    );
    assert!(
        flat(&text).contains("Tests made elsewhere are not known."),
        "{text}"
    );
    assert!(text.lines().all(|l| l.chars().count() <= 80), "{text}");
    let page = std::fs::read_to_string(home.0.join("page.html")).unwrap();
    assert!(page.contains(says), "{page}");

    let both = home.run(&[&args("breakout")[..], &["rsi-reversion"]].concat());
    assert!(
        flat(&both).contains("Tested before: 2 other settings"),
        "{both}"
    );
    let table = home.run(&[&["--csv"], &args(home.rule(12))[..], &["--cpcv"]].concat());
    let rows: Vec<Vec<&str>> = table.lines().map(|l| l.split(',').collect()).collect();
    assert!(rows.iter().all(|r| r.len() == rows[0].len()), "{table}");
    let at = |name: &str| rows[0].iter().position(|h| *h == name).unwrap();
    assert_eq!(rows[1][at("settings_tested_before")], "4");
    assert!(!rows[1][at("all_tries_dsr")].is_empty(), "{table}");
}

#[test]
fn the_list_has_no_prices_and_repeats_each_test() {
    let home = Home::new("list");
    assert!(home.run(&["tested"]).contains("No backtest is saved yet"));
    let options = [home.rule(5), "--slippage", "fixed", "--dividends", "off"];
    let options = [&options[..], &["--cash", "50000"]].concat();
    let made = home.backtest(YEAR, "AAPL,MSFT", &options);
    home.backtest(YEAR, "MSFT", &["breakout"]);

    let all = home.tested(&[]);
    assert_eq!(all["tests"].as_array().unwrap().len(), 2);
    assert_eq!(all["different_settings"], 2);
    assert_eq!(
        all["tests"][0]["strategy"], "breakout",
        "the newest is first"
    );
    assert_eq!(
        home.tested(&["--symbols", "AAPL"])["tests"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let named = home.tested(&["--strategy", "own"]);
    let test = &named["tests"][0];
    assert_eq!(named["tests"].as_array().unwrap().len(), 1);
    let result = &made["result"];
    assert_eq!(test["total_return_pct"], result["total_return_pct"]);
    assert_eq!(
        test["buy_hold_return_pct"],
        made["buy_and_hold"]["total_return_pct"]
    );
    assert_eq!(
        (&test["sharpe"], &test["trades"]),
        (&result["sharpe"], &result["trades"])
    );
    assert_eq!(
        (&test["index_symbol"], &test["index_return_pct"]),
        (&made["index"]["symbol"], &made["index"]["total_return_pct"])
    );
    assert!(test["vs_holding"].is_string(), "{test}");
    let aapl_text = home.run(&["tested", "--symbols", "AAPL"]);
    assert!(
        aapl_text.contains("S&P 500 without dividends")
            && aapl_text.contains("(lost to holding)")
            && aapl_text.contains("one of a basket of 2"),
        "{aapl_text}"
    );
    let missing_text = home.run(&["tested", "--symbols", "NVDA"]);
    assert_eq!(missing_text, "NVDA: not tested.\n");
    assert_eq!(
        (&test["from"], &test["by"]),
        (&"2023-10-01".into(), &"cli".into())
    );
    assert_eq!(test["settings"], "sma_cross fast=5 slow=40");
    assert_eq!(test["size"], "20% of the account");

    // The command makes the same test again.
    let command = test["command"].as_str().unwrap();
    let words: Vec<&str> = command.split(' ').skip(1).collect();
    let again: Value =
        serde_json::from_str(&home.run(&[&["--json"], &words[..]].concat())).unwrap();
    assert_eq!(&again["result"], result, "{command}");
    assert_eq!(home.tested(&[])["different_settings"], 2);

    let line = std::fs::read_to_string(home.log()).unwrap();
    let line: Value = serde_json::from_str(line.lines().next().unwrap()).unwrap();
    for left_out in ["fills", "equity_curve", "bars", "last_bar"] {
        assert!(line.get(left_out).is_none(), "{left_out}");
    }
    let table = home.run(&["--csv", "tested"]);
    assert_eq!(table.lines().count(), 4, "{table}");
    let text = home.run(&["tested"]);
    assert!(
        text.starts_with("3 backtests, 2 different settings."),
        "{text}"
    );
    assert!(text.contains(command), "{text}");
}

#[test]
fn the_log_can_be_turned_off_forgotten_and_missing() {
    let home = Home::new("off");
    home.backtest(YEAR, "AAPL", &[home.rule(5)]);
    let settings = home.0.join("stockwise.toml");
    std::fs::write(&settings, "test_log = false\n").unwrap();
    let kept = std::fs::read(home.log()).unwrap();
    let off = home.backtest(YEAR, "AAPL", &[home.rule(8)]);
    assert!(off.get("tested_before").is_none(), "{off}");
    assert_eq!(std::fs::read(home.log()).unwrap(), kept);
    assert!(
        home.run(&["tested"])
            .contains("New backtests are not saved")
    );
    std::fs::remove_file(&settings).unwrap();

    std::fs::remove_file(home.log()).unwrap();
    let new = home.backtest(YEAR, "AAPL", &["own.toml"]);
    assert_eq!(new["tested_before"]["settings"], 0);

    // A folder in the way of the file: the backtest works all the same, and says what is missing.
    std::fs::remove_file(home.log()).unwrap();
    std::fs::create_dir(home.log()).unwrap();
    let days = ["--from", YEAR.0, "--to", YEAR.1];
    let args = [
        &["--json", "backtest", "own.toml", "--symbols", "AAPL"],
        &days[..],
    ]
    .concat();
    let out = home.output(&args);
    let warning = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{warning}");
    assert!(
        warning.contains("later backtests will not count this one"),
        "{warning}"
    );
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["result"], new["result"]);
}

/// Selling short is another choice than buying, and so is another borrowing rate.
#[test]
fn a_strategy_that_sells_short_is_another_setting_and_can_be_repeated() {
    let home = Home::new("short");
    let rules = |more: &str| {
        let text =
            format!("name = 'own'\nkind = 'sma_cross'\nsize = '20%'\nfast = 5\nslow = 40\n{more}");
        std::fs::write(home.0.join("own.toml"), text).unwrap();
        home.backtest(YEAR, "AAPL", &["own.toml"])
    };
    let before = |made: &Value| made["tested_before"]["settings"].as_u64().unwrap();
    assert_eq!(before(&rules("")), 0);
    let short = rules("side = 'short'\nborrow_rate = '3%'\n");
    assert_eq!(before(&short), 1);
    assert_eq!(short["result"]["fills"][0]["side"], "Sell");
    // The same again, and the first one, are no new settings.
    assert_eq!(before(&rules("side = 'short'\nborrow_rate = '3%'\n")), 1);
    assert_eq!(before(&rules("side = 'short'\nborrow_rate = '9%'\n")), 2);
    assert_eq!(before(&rules("side = 'long'\n")), 2);

    let list = home.tested(&[]);
    assert_eq!(list["different_settings"], 3, "{list:#}");
    let settings = |n: usize| list["tests"][n]["settings"].as_str().unwrap();
    assert_eq!(settings(0), "sma_cross fast=5 slow=40");
    assert!(
        settings(1).contains("short") && settings(1).contains('9'),
        "{}",
        settings(1)
    );
    // Its file has the last settings, so it is put back for the command.
    let again = rules("side = 'short'\nborrow_rate = '3%'\n");
    let command = list["tests"][3]["command"].as_str().unwrap();
    let words: Vec<&str> = command.split(' ').skip(1).collect();
    let words = [&["--json"], &words[..]].concat();
    let repeated: Value = serde_json::from_str(&home.run(&words)).unwrap();
    assert_eq!(repeated["result"], again["result"], "{command}");
}
