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
        for symbol in ["AAPL", "MSFT", "NSE-RAW:INFY.NS", "NSE-RAW:TCS.NS"] {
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
            if symbol.starts_with("NSE-RAW:") {
                let (first, end) = (FIRST_DAY * DAY_NS, (FIRST_DAY + DAYS) * DAY_NS);
                vault
                    .add_coverage(&id, SegmentKind::Bars1d, first, end)
                    .unwrap();
            }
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
            .env_remove("STOCKWISE_DATA_DIR")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME")
            // Nothing may be downloaded.
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    /// What a terminal gets from the program, by way of `script`. `None` where that is not installed.
    fn on_a_terminal(&self, args: &[&str]) -> Option<String> {
        let program = env!("CARGO_BIN_EXE_stockwise");
        let own = self.command(&[]);
        let mut script = Command::new("script");
        if cfg!(target_os = "macos") {
            script.args(["-q", "/dev/null", program]).args(args);
        } else {
            let line = format!("'{program}' {}", args.join(" "));
            script.args(["-qec", &line, "/dev/null"]);
        }
        for (name, value) in own.get_envs() {
            match value {
                Some(value) => script.env(name, value),
                None => script.env_remove(name),
            };
        }
        let out = script.current_dir(&self.0).stdin(Stdio::null()).output();
        match out {
            Ok(out) => Some(String::from_utf8_lossy(&out.stdout).into_owned()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => panic!("{e}"),
        }
    }
}

/// What stays on each line of a terminal when `\r\x1b[K` clears it.
fn left_on_screen(text: &str) -> Vec<&str> {
    let lines = text.lines();
    lines
        .map(|line| line.trim_end_matches('\r').rsplit("\r\u{1b}[K").next())
        .map(Option::unwrap)
        .collect()
}

#[test]
fn a_terminal_line_about_progress_is_gone_before_anything_else_is_printed() {
    let home = Home::new("terminal");
    for (args, progress, message) in [
        // Refused before anything is loaded.
        (
            &[
                "backtest",
                "sma-cross",
                "--symbols",
                "NSE-RAW:INFY.NS,NSE-RAW:TCS.NS",
            ][..],
            "1 of 2: NSE-RAW:INFY.NS: loading prices",
            "Error",
        ),
        // The exchange's files are all there, so nothing is downloaded and only their note is printed.
        (
            &[
                "backtest",
                "breakout",
                "--source",
                "nse",
                "--symbols",
                "INFY.NS,TCS.NS",
                "--from",
                "2023-02-10",
                "--to",
                "2023-03-31",
            ],
            "1 of 2: INFY.NS: loading prices",
            "note: AUTO:INFY.NS prices are from the official NSE daily files",
        ),
        // The feed cannot be reached.
        (
            &["backtest", "sma-cross", "--symbols", "NVDA,AMZN"],
            "1 of 2: NVDA: loading prices",
            "Error",
        ),
        // Only the feed knows what these are quoted in.
        (
            &["run", "sma-cross", "--symbols", "AAPL,VOD.L,BP.L"],
            "1 of 2: VOD.L: loading currencies",
            "Error",
        ),
    ] {
        if args.contains(&"--source") && !stockwise_venues::feeds::bhavcopy::ENABLED {
            continue;
        }
        let Some(text) = home.on_a_terminal(args) else {
            return;
        };
        assert!(text.contains(progress), "{args:?}: {text:?}");
        let screen = left_on_screen(&text);
        assert!(
            screen.iter().any(|line| line.starts_with(message)),
            "{args:?}: {screen:?}"
        );
        assert!(
            screen.iter().all(|line| !line.contains(" of 2: ")),
            "{args:?}: {screen:?}"
        );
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
