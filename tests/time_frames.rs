//! `backtest --resolution` with the real program, on the user's own prices. Offline.
#![cfg(unix)]

mod offline;

use offline::offline;
use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Output};

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Home {
    /// With `days` weekdays from Monday 3 January 2022 on, and the minutes of ten sessions in June 2026.
    fn new(tag: &str, days: i64) -> Self {
        let home =
            std::env::temp_dir().join(format!("stockwise-frames-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let home = Self(home);
        let date = |n: i64| {
            let day = chrono::NaiveDate::from_ymd_opt(2022, 1, 3).unwrap();
            day + chrono::Days::new(u64::try_from(n / 5 * 7 + n % 5).unwrap())
        };
        home.import("1d", (0..days).map(|n| date(n).to_string()));
        let minutes = (0..3_900).map(|n| {
            let (day, minute) = (n / 390, 570 + n % 390);
            let day = 1 + day / 5 * 7 + day % 5;
            format!(
                "2026-06-{day:02}T{:02}:{:02}:00-04:00",
                minute / 60,
                minute % 60
            )
        });
        home.import("1m", minutes);
        home
    }

    /// Prices that go up and down, a little higher each time.
    fn import(&self, resolution: &str, times: impl Iterator<Item = String>) {
        let mut text = String::from("Date,Open,High,Low,Close,Volume\n");
        let close = |n: i64| 100 + (n % 60 - 30).abs() + n * 7 % 5 + n / 100;
        for (n, time) in (0..).zip(times) {
            let (open, close) = (close(n + 3), close(n));
            let (high, low) = (open.max(close) + 1, open.min(close) - 1);
            text.push_str(&format!(
                "{time},{open},{high},{low},{close},{}\n",
                5_000 + n % 9
            ));
        }
        let file = format!("{resolution}.csv");
        std::fs::write(self.0.join(&file), text).unwrap();
        let adjusted = ["--split-adjusted", "yes", "--resolution", resolution];
        let out = self.run(&[&["vault", "import", "AAPL", &file], &adjusted[..]].concat());
        assert!(out.status.success(), "{out:?}");
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
        command
            .args(args)
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env_remove("STOCKWISE_DATA_DIR")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME");
        offline(&mut command);
        command.output().unwrap()
    }

    fn test(&self, resolution: &str, options: &[&str]) -> Result<Value, String> {
        let test = ["--json", "backtest", "sma-cross", "--own-prices"];
        let on = ["--symbols", "AAPL", "--resolution", resolution];
        let out = self.run(&[&test[..], &on, options].concat());
        if out.status.success() {
            return Ok(serde_json::from_slice(&out.stdout).unwrap());
        }
        Err(String::from_utf8(out.stderr).unwrap())
    }
}

/// The figures below are from the version before the other bar sizes.
#[test]
fn daily_and_one_minute_results_are_as_before() {
    let home = Home::new("before", 600);
    let checks = ["--walkforward", "--cpcv", "--monte-carlo", "50"];
    for (resolution, figures) in [("1d", DAILY), ("1m", MINUTES)] {
        let out = home.test(resolution, &checks).unwrap();
        let result = &out["result"];
        let found = [
            &out["bars"],
            &result["final_equity"],
            &result["sharpe"],
            &result["sortino"],
            &result["trades"],
            &out["walk_forward"]["avg_oos_sharpe"],
            &out["cpcv"]["trials"][0]["sharpe"],
            &out["cpcv"]["pbo"]["median_oos_sharpe"],
            &out["monte_carlo"]["return_p50_pct"],
            &out["buy_and_hold"]["final_equity"],
        ];
        let found = found.map(|v| match v {
            Value::String(text) => text.clone(),
            Value::Number(n) if n.is_f64() => format!("{:.9}", n.as_f64().unwrap()),
            other => other.to_string(),
        });
        assert_eq!(found.join(", "), figures, "{resolution}");
    }
}

#[test]
fn hours_and_weeks_are_built_from_the_users_own_prices() {
    // Ends on a Wednesday.
    let home = Home::new("built", 598);
    for (resolution, bars, last) in [
        // 70 hours, of which 30 get the averages ready.
        ("1h", 40, "2026-06-12T19:30:00Z"),
        ("30m", 100, "2026-06-12T19:30:00Z"),
        // 119 whole weeks.
        ("1w", 89, "2024-04-08"),
    ] {
        let out = home.test(resolution, &[]).unwrap();
        assert_eq!(out["bars"], bars, "{resolution}");
        assert_eq!(out["last_bar"], last, "{resolution}");
    }
    // The command on the saved page repeats the test.
    let test = ["backtest", "sma-cross", "--own-prices", "--symbols", "AAPL"];
    let page = ["--resolution", "1w", "--report", "page.html"];
    assert!(home.run(&[&test[..], &page].concat()).status.success());
    let page = std::fs::read_to_string(home.0.join("page.html")).unwrap();
    assert!(page.contains("89 weekly bars"), "{page}");
    let command = "--from 2022-08-01 --to 2024-04-12 --resolution 1w --own-prices";
    assert!(page.contains(command), "{page}");
    let dates = ["--from", "2022-08-01", "--to", "2024-04-12"];
    let (again, first) = (
        home.test("1w", &dates).unwrap(),
        home.test("1w", &[]).unwrap(),
    );
    assert_eq!(again["result"], first["result"]);
}

#[test]
fn what_cannot_be_tested_is_refused_in_plain_words() {
    let home = Home::new("refused", 100);
    let slow = "name = 'slow'\nkind = 'sma_cross'\norder_qty = '1'\nfast = 20\nslow = 200\n";
    std::fs::write(home.0.join("slow.toml"), slow).unwrap();
    let slow = ["backtest", "slow.toml", "--own-prices", "--symbols", "AAPL"];
    let out = home.run(&[&slow[..], &["--resolution", "1h"]].concat());
    let why = String::from_utf8(out.stderr).unwrap();
    assert!(!out.status.success());
    assert!(
        why.contains("its 1-minute prices give 70, from 2026-06-01 on"),
        "{why}"
    );
    assert!(why.contains("about a month"), "{why}");
    for (resolution, options, why) in [
        (
            "1h",
            &["--from", "2026-05-01"][..],
            "the test was to begin on 2026-05-01",
        ),
        // Twenty weeks.
        ("1w", &[], "needs 30 weekly bars of"),
        ("4h", &[], "expected one of 1m, 5m, 15m, 30m, 1h, 1d, 1w"),
    ] {
        let said = home.test(resolution, options).unwrap_err();
        assert!(said.contains(why), "{said}");
    }
    let out = home.run(&["vault", "pull", "AAPL", "--resolution", "1h"]);
    let why = String::from_utf8(out.stderr).unwrap();
    assert!(why.contains("Other sizes are not saved"), "{why}");
}

const DAILY: &str = "350, 99993.89768582, -0.148926300, -0.200129864, 5, -0.345295312, -0.148926300, 1.719998399, -0.011806997, 114094.0800";
const MINUTES: &str = "3650, 99805.94772790, -0.445415351, -0.585732211, 60, -0.437765897, -0.445415351, 1.414469712, -0.226982465, 141550.0800";
