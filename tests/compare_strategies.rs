//! `backtest` with several strategies. The real program with saved prices. Offline.
#![cfg(unix)]

use rust_decimal::Decimal;
use serde_json::Value;
use std::path::PathBuf;
use std::process::Command;
use stockwise_types::{Bar, InstrumentId, Price};
use stockwise_vault::{SegmentKind, Vault};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
/// 2023-01-01.
const FIRST_DAY: i64 = 19_358;
const DAYS: i64 = 700;

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Home {
    fn new(tag: &str) -> Self {
        let home = format!("stockwise-compare-{tag}-{}", std::process::id());
        let home = std::env::temp_dir().join(home);
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let data = if cfg!(target_os = "macos") {
            "Library/Application Support"
        } else {
            ".local/share"
        };
        let vault = Vault::open(&home.join(data).join("stockwise/vault")).unwrap();
        for (symbol, length) in [("AAPL", 60), ("^GSPC", 90), ("^SP500TR", 90)] {
            let id: InstrumentId = symbol.parse().unwrap();
            let price = |v: i64| Price::try_new(Decimal::new(v, 1)).unwrap();
            let bars: Vec<Bar> = (0..DAYS)
                .map(|day| {
                    // Up and down on a slow rise, with some noise.
                    let wave = 8 * (day % length - length / 2).abs();
                    let close = 1_000 + wave + day / 3 + day * day % 23;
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
                })
                .collect();
            let kind = SegmentKind::Bars1d;
            let all = (FIRST_DAY * DAY_NS, (FIRST_DAY + DAYS) * DAY_NS);
            vault.write_bars(&id, kind, &bars).unwrap();
            vault.add_coverage(&id, kind, all.0, all.1).unwrap();
            vault.replace_dividends(&id, kind, all, &[], all).unwrap();
        }
        let file = "name = 'dip'\nkind = 'rules'\nsize = '20%'\nentry = ['rsi(14) < 45']\n\
                    exit = ['rsi(14) > 55']\n";
        std::fs::write(home.join("dip.toml"), file).unwrap();
        Self(home)
    }

    fn backtest(
        &self,
        format: &[&str],
        strategies: &[&str],
        options: &[&str],
    ) -> Result<String, String> {
        let days = ["--from", "2023-10-01", "--to", "2024-11-20"];
        let symbols = ["--symbols", "AAPL"];
        self.run(&[format, &["backtest"], strategies, &symbols, &days, options].concat())
    }

    fn run(&self, args: &[&str]) -> Result<String, String> {
        let out = Command::new(env!("CARGO_BIN_EXE_stockwise"))
            .args(args)
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env_remove("STOCKWISE_DATA_DIR")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME")
            // Nothing may be downloaded.
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .output()
            .unwrap();
        if out.status.success() {
            Ok(String::from_utf8(out.stdout).unwrap())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).into())
        }
    }

    fn json(&self, strategies: &[&str], options: &[&str]) -> Value {
        let text = self.backtest(&["--json"], strategies, options).unwrap();
        serde_json::from_str(&text).unwrap()
    }
}

const ALL: [&str; 3] = ["sma-cross", "breakout", "dip.toml"];
const CHECKS: [&str; 4] = ["--walkforward", "--cpcv", "--monte-carlo", "200"];

#[test]
fn each_strategy_does_what_it_does_alone_and_the_checks_count_all() {
    let home = Home::new("json");
    let compared = home.json(&ALL, &CHECKS);
    let strategies = compared["strategies"].as_array().unwrap();
    assert_eq!(strategies.len(), 3);
    let mut sets = 0;
    for (name, together) in ALL.iter().zip(strategies) {
        let mut alone = home.json(&[name], &CHECKS);
        // Alone, the settings around one strategy are the whole choice.
        let own = alone.as_object_mut().unwrap().remove("cpcv").unwrap();
        // It was tested with the others before, which is said once for all when they are compared.
        let before = alone.as_object_mut().unwrap().remove("tested_before");
        assert_eq!(before.unwrap()["settings"], 2, "{name}");
        sets += own["trials"].as_array().unwrap().len();
        assert_eq!(&alone, together, "{name}");
        assert!(
            together["result"]["fills"].as_array().unwrap().len() > 2,
            "{name}"
        );
    }

    let highest = &compared["highest_sharpe"];
    assert_eq!(highest["tries"], 3);
    let sharpe = |s: &Value| s["result"]["sharpe"].as_f64().unwrap();
    let best = strategies
        .iter()
        .max_by(|a, b| sharpe(a).total_cmp(&sharpe(b)));
    let best = best.unwrap();
    assert_eq!(highest["strategy"], best["result"]["strategy"]);
    // Alone it is one try. Among three the same result is worth less.
    let one_try = best["result"]["dsr"].as_f64().unwrap();
    assert!(highest["deflated_sharpe"].as_f64().unwrap() < one_try);

    assert_eq!(compared["cpcv"]["trials"].as_array().unwrap().len(), sets);
    assert_eq!(compared["cpcv"]["pbo"]["n_trials"], sets);
    let first = compared["monte_carlo_first_pct"].as_array().unwrap().iter();
    let sum: f64 = first.map(|v| v.as_f64().unwrap()).sum();
    assert!((sum - 100.0).abs() < 1e-6, "{sum}");
    let folds = strategies[0]["walk_forward"]["folds"]
        .as_array()
        .unwrap()
        .len();
    let choice = &compared["walk_forward_choice"];
    assert_eq!(choice["chosen"].as_array().unwrap().len(), folds);
    assert!(choice["avg_oos_return_pct"].is_f64());
}

#[test]
fn a_comparison_is_readable_as_text_and_csv() {
    let home = Home::new("text");
    let text = home.backtest(&[], &ALL, &CHECKS).unwrap();
    for words in [
        "Comparing 3 strategies on AAPL (",
        "Buy and hold",
        "S&P 500",
        "has the highest Sharpe ratio",
        "luckiest of 3",
        "Choosing the strategy with the highest",
        "first in",
        "breakout: lookback=20",
    ] {
        assert!(text.contains(words), "{words} is not in\n{text}");
    }
    let before_checks = text.split("  Walk-Forward").next().unwrap();
    for line in before_checks.lines() {
        assert!(line.chars().count() <= 80, "{line}");
    }

    let table = home.backtest(&["--csv"], &ALL, &["--cpcv"]).unwrap();
    let rows: Vec<Vec<&str>> = table.lines().map(|l| l.split(',').collect()).collect();
    assert!(rows.iter().all(|r| r.len() == rows[0].len()), "{table}");
    let at = |name: &str| rows[0].iter().position(|h| *h == name).unwrap();
    let names: Vec<&str> = rows[1..4].iter().map(|r| r[at("strategy")]).collect();
    assert_eq!(names, ["sma-cross", "breakout", "dip"]);
    assert!(
        rows[1..4]
            .iter()
            .all(|r| r[at("strategies_compared")] == "3")
    );
    let deflated = rows[1..4]
        .iter()
        .filter(|r| !r[at("highest_sharpe_dsr")].is_empty());
    assert_eq!(deflated.count(), 1);
    let last = rows.last().unwrap();
    assert_eq!(last[at("strategy")], "dip");
    assert!(
        last[at("trial_params")].starts_with("dip: rsi("),
        "{last:?}"
    );
}

#[test]
fn a_comparison_on_own_prices_names_them_and_not_the_download() {
    let home = Home::new("own");
    let mut file = "date,open,high,low,close,volume\n".to_string();
    for day in 0..DAYS {
        let date = chrono::DateTime::from_timestamp_nanos((FIRST_DAY + day) * DAY_NS);
        // Dearer than the saved prices, and with waves of another length.
        let close = 5_000 + 30 * (day % 44 - 22).abs() + day;
        file.push_str(&format!(
            "{},{close},{close},{close},{close},100000\n",
            date.format("%Y-%m-%d")
        ));
    }
    std::fs::write(home.0.join("mine.csv"), file).unwrap();
    let import = [
        "vault",
        "import",
        "AAPL",
        "mine.csv",
        "--split-adjusted",
        "no",
    ];
    home.run(&import).unwrap();

    let two = ["sma-cross", "breakout"];
    let compared = home.json(&two, &["--own-prices"]);
    for (name, together) in two.iter().zip(compared["strategies"].as_array().unwrap()) {
        assert_eq!(together["source"], "own");
        // The index is a downloaded one, and that does not change where the prices are from.
        assert!(together["index"].is_object(), "{}", together["index_note"]);
        assert!(together["last_bar"].is_string(), "{together}");
        assert_eq!(together["dividends"]["counted"], false);
        let mut alone = home.json(&[name], &["--own-prices"]);
        alone.as_object_mut().unwrap().remove("tested_before");
        assert_eq!(together, &alone, "{name}");
        let price = &together["result"]["fills"][0]["fill_price"];
        assert!(
            price.as_str().unwrap().parse::<f64>().unwrap() > 4_000.0,
            "{price}"
        );
    }
    let text = home.backtest(&[], &two, &["--own-prices"]).unwrap();
    let prices = |text: &str| {
        let line = text.lines().find(|l| l.starts_with("  Prices"));
        line.unwrap_or_else(|| panic!("{text}")).to_string()
    };
    let own = prices(&text);
    assert!(
        own.starts_with("  Prices       : your own file, last bar "),
        "{own}"
    );
    let alone = home
        .backtest(&[], &["sma-cross"], &["--own-prices"])
        .unwrap();
    assert_eq!(own, prices(&alone));
    let downloaded = prices(&home.backtest(&[], &two, &[]).unwrap());
    assert!(
        downloaded.starts_with("  Prices       : Yahoo Finance, last bar "),
        "{downloaded}"
    );
    // It is about the prices, not about one of the strategies.
    assert_eq!(text.matches("not adjusted for").count(), 1, "{text}");
    assert!(
        !home
            .backtest(&[], &two, &[])
            .unwrap()
            .contains("your own file")
    );
}

#[test]
fn a_comparison_that_cannot_work_is_refused() {
    let home = Home::new("refused");
    let refused = |strategies: &[&str], options: &[&str]| {
        home.backtest(&[], strategies, options).unwrap_err()
    };
    let twice = refused(&["breakout", "sma-cross", "breakout"], &[]);
    assert!(
        twice.contains("two of the strategies are called `breakout`"),
        "{twice}"
    );
    let page = refused(&["breakout", "sma-cross"], &["--report", "both.html"]);
    assert!(page.contains("page of one strategy"), "{page}");
    assert!(!home.0.join("both.html").exists());
    let missing = refused(&["breakout", "nothing.toml"], &[]);
    assert!(missing.contains("`nothing.toml`"), "{missing}");
}

/// A strategy that sells short beside one that buys: each keeps its own terms.
#[test]
fn a_short_strategy_can_be_compared_and_works_nowhere_else() {
    let home = Home::new("short");
    let file = "name = 'down'\nkind = 'breakout'\nlookback = 10\nsize = '20%'\nside = 'short'\n\
                borrow_rate = '6%'\n";
    std::fs::write(home.0.join("down.toml"), file).unwrap();
    let compared = home.json(&["breakout", "down.toml"], &CHECKS);
    let strategies = compared["strategies"].as_array().unwrap();
    for (name, together) in ["breakout", "down.toml"].iter().zip(strategies) {
        let mut alone = home.json(&[name], &CHECKS);
        alone.as_object_mut().unwrap().remove("cpcv");
        alone.as_object_mut().unwrap().remove("tested_before");
        assert_eq!(&alone, together, "{name}");
    }
    let first = |n: usize| &strategies[n]["result"]["fills"][0]["side"];
    assert_eq!(
        (first(0).as_str(), first(1).as_str()),
        (Some("Buy"), Some("Sell"))
    );
    assert!(strategies[0]["result"].get("short").is_none());

    let text = home
        .backtest(&[], &["down.toml"], &["--report", "down.html"])
        .unwrap();
    assert!(
        text.contains("Borrowing") && text.contains("at 6% a year"),
        "{text}"
    );
    let page = std::fs::read_to_string(home.0.join("down.html")).unwrap();
    assert!(page.contains("on, borrowing cost"));
    // The page has the file as it is, of a strategy that buys as well.
    assert!(
        page.contains("side = &#39;short&#39;") || page.contains("side = 'short'"),
        "{page}"
    );
    home.backtest(&[], &["dip.toml"], &["--report", "dip.html"])
        .unwrap();
    let page = std::fs::read_to_string(home.0.join("dip.html")).unwrap();
    assert!(page.contains("rsi(14) &lt; 45") && !page.contains("changed or removed"));

    let why = home
        .run(&["run", "./down.toml", "--symbols", "AAPL"])
        .unwrap_err();
    assert!(why.contains("backtests only"), "{why}");
}

#[test]
fn the_starting_cash_comes_from_the_option_or_the_settings() {
    let home = Home::new("cash");
    let began = |options: &[&str]| -> Decimal {
        let out = home.json(&["dip.toml"], options);
        let result = &out["result"];
        let number = |v: &Value| v.as_str().unwrap().parse::<Decimal>().unwrap();
        let cash = number(&result["initial_cash"]["amount"]);
        let gain = number(&result["final_equity"]) / cash - Decimal::ONE;
        let shown = result["total_return_pct"].as_f64().unwrap();
        let shown = Decimal::try_from(shown).unwrap();
        assert!((gain * Decimal::ONE_HUNDRED - shown).abs() < Decimal::new(1, 4));
        cash
    };
    let account = || -> Value {
        let text = home.run(&["--json", "order", "positions"]).unwrap();
        serde_json::from_str(&text).unwrap()
    };
    assert_eq!(began(&[]), Decimal::from(100_000));
    assert_eq!(began(&["--cash", "500000"]), Decimal::from(500_000));

    let settings = home.0.join("stockwise.toml");
    std::fs::write(&settings, "[paper]\ncash = { USD = \"20000\" }\n").unwrap();
    assert_eq!(began(&[]), Decimal::from(20_000));
    assert_eq!(began(&["--cash", "500000"]), Decimal::from(500_000));
    let text = home.backtest(&[], &["dip.toml"], &[]).unwrap();
    assert!(text.contains("20,000"), "{text}");

    // A view shows what a new account would have; the first command that opens it gives it that.
    let new = account();
    assert!(new.to_string().contains("20000"), "{new}");
    std::fs::write(&settings, "[paper]\ncash = { USD = \"30000\" }\n").unwrap();
    assert_eq!(account(), new, "an account that has begun changed");

    for wrong in ["0", "-5", "lots"] {
        let option = format!("--cash={wrong}");
        let err = home.backtest(&[], &["dip.toml"], &[&option]).unwrap_err();
        assert!(err.contains("--cash"), "{err}");
    }
}
