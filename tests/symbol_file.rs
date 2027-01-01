//! `--file`: the symbols of `backtest`, `run`, `vault pull` and `signal check` from a text file. The real
//! program with saved prices. Offline.
#![cfg(unix)]

use rust_decimal::Decimal;
use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Output};
use stockwise_types::{Bar, InstrumentId, Price};
use stockwise_vault::{SegmentKind, Vault};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
/// 2023-01-01.
const FIRST_DAY: i64 = 19_358;
const DAYS: i64 = 200;
const LIST: &str = "# Two shares\nAAPL, MSFT  # both in dollars\n";

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Home {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-symbol-file-{tag}-{}", std::process::id());
        let home = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("lists")).unwrap();
        let home = Self(home);
        let vault = Vault::open(&home.data().join("vault")).unwrap();
        for symbol in ["AAPL", "MSFT"] {
            let id: InstrumentId = symbol.parse().unwrap();
            let price = |v: i64| Price::try_new(Decimal::new(v, 1)).unwrap();
            let bars: Vec<Bar> = (0..DAYS)
                .map(|day| {
                    let close = 1_000 + 8 * (day % 60 - 30).abs() + day / 3;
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
        home.list(LIST);
        home
    }

    /// The usual folder for what the program saves.
    fn data(&self) -> PathBuf {
        let parent = if cfg!(target_os = "macos") {
            "Library/Application Support"
        } else {
            ".local/share"
        };
        self.0.join(parent).join("stockwise")
    }

    fn list(&self, text: &str) {
        std::fs::write(self.0.join("lists/us.txt"), text).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
        // Settings of the person who runs this could let it reach the internet.
        for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"] {
            command
                .env_remove(name)
                .env_remove(name.to_ascii_lowercase());
        }
        command
            .args(args)
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env_remove("STOCKWISE_DATA_DIR")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME")
            // Nothing may be downloaded.
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .output()
            .unwrap()
    }

    fn backtest(&self, format: &[&str], strategies: &[&str], options: &[&str]) -> Output {
        let file = ["--file", "lists/us.txt"];
        let days = ["--from", "2023-03-01", "--to", "2023-07-15"];
        self.run(&[format, &["backtest"], strategies, &file, &days, options].concat())
    }

    /// The message of a command that fails with `--json`, and its code.
    fn refusal(&self, args: &[&str]) -> (String, String) {
        let out = self.run(&[&["--json"], args].concat());
        assert!(!out.status.success(), "{args:?}: {out:?}");
        let err = String::from_utf8(out.stderr).unwrap();
        let line = err.lines().last().unwrap();
        let json: Value = serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {err}"));
        let text = |key: &str| json["error"][key].as_str().unwrap().to_string();
        (text("code"), text("message"))
    }
}

fn stdout(out: &Output) -> String {
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    String::from_utf8(out.stdout.clone()).unwrap()
}

#[test]
fn a_backtest_reads_the_list_and_every_report_names_it() {
    let home = Home::new("backtest");
    let page = ["--report", "page.html"];
    let text = stdout(&home.backtest(&[], &["sma-cross"], &page));
    assert!(text.contains("Backtest: sma-cross on AAPL,MSFT"), "{text}");
    assert!(
        text.contains("  Symbols      : 2 from `us.txt`\n"),
        "{text}"
    );
    let page = std::fs::read_to_string(home.0.join("page.html")).unwrap();
    assert!(page.contains("AAPL, MSFT (2 from `us.txt`)"), "{page}");
    // The page can be passed on, so it does not say where the file is.
    assert!(!page.contains("lists/"));
    // It can be repeated without the file.
    assert!(page.contains("--symbols AAPL,MSFT"));

    let json = stdout(&home.backtest(&["--json"], &["sma-cross"], &[]));
    let json: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(json["symbol"], "AUTO:AAPL,AUTO:MSFT");
    assert_eq!(json["symbols_file"], "us.txt");

    let csv = home.backtest(&["--csv"], &["sma-cross"], &[]);
    let err = String::from_utf8_lossy(&csv.stderr);
    assert!(err.contains("note: symbols: 2 from `us.txt`"), "{err}");

    let compared = stdout(&home.backtest(&[], &["sma-cross", "breakout"], &[]));
    assert!(
        compared.contains("  Symbols      : 2 from `us.txt`\n"),
        "{compared}"
    );
}

#[test]
fn a_mistake_in_the_list_stops_every_command_before_it_starts() {
    let home = Home::new("mistake");
    home.list("AAPL\n\nMSFT\nAAPL\n");
    let commands: [&[&str]; 6] = [
        &["backtest", "sma-cross"],
        &["run", "sma-cross"],
        &["run", "sma-cross", "--once"],
        &["vault", "pull"],
        &["signal", "check", "sma-cross"],
        &["screen", "check", "basket.toml"],
    ];
    for command in commands {
        let (code, why) = home.refusal(&[command, &["--file", "lists/us.txt"]].concat());
        assert_eq!(code, "invalid_input", "{command:?}");
        assert_eq!(
            why, "`us.txt` has a mistake: line 4: `AAPL` is there twice, first in line 1",
            "{command:?}"
        );
    }
}

#[test]
fn the_list_is_never_looked_for_in_the_folder_for_everything() {
    let home = Home::new("folder");
    home.list("AAPL\nAAPL\n");
    // A list without a mistake, at the same place in the other folder.
    let data = home.data();
    std::fs::create_dir_all(data.join("lists")).unwrap();
    std::fs::write(data.join("lists/us.txt"), LIST).unwrap();
    let folder = ["--data-dir", data.to_str().unwrap()];
    let file = ["--file", "lists/us.txt"];
    for command in [
        &["backtest", "sma-cross"][..],
        &["run", "sma-cross"],
        &["run", "sma-cross", "--once"],
        &["vault", "pull"],
        &["signal", "check", "sma-cross"],
        &["screen", "check", "basket.toml"],
    ] {
        let (_, why) = home.refusal(&[&folder, command, &file].concat());
        assert!(why.contains("line 2: `AAPL` is there twice"), "{why}");
    }
    home.list(LIST);
    std::fs::write(data.join("lists/us.txt"), "AAPL\nAAPL\n").unwrap();
    let text = stdout(&home.backtest(&folder, &["sma-cross"], &[]));
    assert!(text.contains("2 from `us.txt`"), "{text}");
}

#[test]
fn a_symbol_without_prices_is_named_with_its_line() {
    let home = Home::new("unknown");
    home.list("AAPL\nMSFT\n\nNOSU\n");
    let backtest = ["backtest", "sma-cross", "--file", "lists/us.txt"];
    let (_, why) = home.refusal(&backtest);
    assert!(why.starts_with("line 4 of `us.txt`: "), "{why}");
    home.list("AAPL\nMSFT\n\nINFY.NS\n");
    let (_, why) = home.refusal(&backtest);
    assert!(why.starts_with("lines 1 and 4 of `us.txt`: "), "{why}");
}

#[test]
fn a_file_and_typed_symbols_do_not_mix() {
    let home = Home::new("mix");
    let file = ["--file", "lists/us.txt"];
    for typed in [
        &["backtest", "sma-cross", "--symbols", "AAPL"][..],
        &["run", "sma-cross", "--symbols", "AAPL"],
        &["vault", "pull", "AAPL"],
        &["vault", "pull", "--market", "nse"],
        &["vault", "pull", "--source", "nse"],
    ] {
        let (code, why) = home.refusal(&[typed, &file].concat());
        assert_eq!(code, "usage", "{typed:?}");
        assert!(why.contains("cannot be used with"), "{typed:?}: {why}");
    }
}
