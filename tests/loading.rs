//! What `run` and `backtest` say while they load. The real program with saved prices. Offline.
#![cfg(unix)]

use rust_decimal::Decimal;
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use stockwise_types::{Bar, InstrumentId, Price};
use stockwise_vault::{SegmentKind, Vault};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
/// 2023-01-01.
const FIRST_DAY: i64 = 19_358;
const DAYS: i64 = 100;

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Home {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-loading-{tag}-{}", std::process::id());
        let home = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let data = if cfg!(target_os = "macos") {
            "Library/Application Support"
        } else {
            ".local/share"
        };
        let vault = Vault::open(&home.join(data).join("stockwise/vault")).unwrap();
        for symbol in ["AAPL", "MSFT"] {
            let id: InstrumentId = symbol.parse().unwrap();
            let price = Price::try_new(Decimal::from(100)).unwrap();
            let bars: Vec<Bar> = (FIRST_DAY..FIRST_DAY + DAYS)
                .map(|day| Bar {
                    instrument: id.clone(),
                    open_ts_ns: day * DAY_NS,
                    close_ts_ns: (day + 1) * DAY_NS - 1,
                    open: price,
                    high: price,
                    low: price,
                    close: price,
                    volume: Decimal::from(100_000),
                })
                .collect();
            vault.write_bars(&id, SegmentKind::Bars1d, &bars).unwrap();
        }
        Self(home)
    }

    fn command(&self, args: &[&str]) -> Command {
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
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME")
            // Nothing may be downloaded.
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }
}

#[test]
fn run_says_first_what_it_loads_and_keeps_the_output_for_programs() {
    let home = Home::new("run");
    for (symbols, first) in [
        ("AAPL,MSFT", "loading the prices of 2 symbols"),
        ("AAPL", "loading the prices of AAPL"),
    ] {
        let args = ["--json", "run", "sma-cross", "--symbols", symbols];
        let mut child = home.command(&args).spawn().unwrap();
        let mut line = String::new();
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        stderr.read_line(&mut line).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(line, format!("{first}\n"));
        let mut out = String::new();
        child.stdout.unwrap().read_to_string(&mut out).unwrap();
        assert_eq!(out, "");
    }
}

#[test]
fn nothing_rewrites_a_line_when_the_output_is_not_a_terminal() {
    let home = Home::new("backtest");
    let args = ["backtest", "sma-cross", "--symbols", "AAPL,MSFT", "--json"];
    let out = home.command(&args).output().unwrap();
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(out.status.success(), "{err}");
    assert!(!err.contains(['\r', '\u{1b}']), "{err:?}");
    serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap();
}
