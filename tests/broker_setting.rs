//! `broker` in the settings file reaches the charges of a backtest and of the MCP server. Offline.
#![cfg(unix)]

use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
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

fn stockwise(home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
    command
        .args(args)
        .current_dir(home)
        .env("HOME", home)
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_CONFIG_HOME")
        // Nothing may be downloaded.
        .env("HTTPS_PROXY", "http://127.0.0.1:1");
    command
}

fn backtest(home: &Path) -> Value {
    let args = ["--json", "backtest", "sma-cross", "--symbols", "INFY.NS"];
    let dates = ["--from", "2023-01-01", "--to", "2023-12-20"];
    let out = stockwise(home, &args).args(dates).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    serde_json::from_slice(&out.stdout).unwrap()
}

/// The answer of the MCP server's `run_backtest`.
fn served(home: &Path) -> Value {
    let mut server = stockwise(home, &["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
    let hello = json!({
        "protocolVersion": "2025-06-18",
        "capabilities": {},
        "clientInfo": { "name": "test", "version": "0" },
    });
    let call = json!({
        "name": "run_backtest",
        "arguments": {
            "strategy": "sma-cross", "symbol": "INFY.NS", "from": "2023-01-01", "to": "2023-12-20",
        },
    });
    let hello = json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": hello });
    writeln!(input, "{hello}").unwrap();
    lines.next().unwrap().unwrap();
    let ready = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    let call = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": call });
    writeln!(input, "{ready}\n{call}").unwrap();
    let answer: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    server.kill().unwrap();
    server.wait().unwrap();
    let text = answer["result"]["content"][0]["text"].as_str();
    serde_json::from_str(text.unwrap_or_else(|| panic!("{answer}"))).unwrap()
}

#[test]
fn the_broker_line_reaches_a_backtest_and_the_mcp_server() {
    let home = std::env::temp_dir().join(format!("stockwise-broker-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    save_history(&home);
    let mut fees = Vec::new();
    for (settings, model) in [
        ("", "in-delivery"),
        ("broker = \"zerodha\"\n", "zerodha-delivery"),
    ] {
        std::fs::write(home.join("stockwise.toml"), settings).unwrap();
        let (cli, mcp) = (backtest(&home), served(&home));
        assert_eq!(cli["cost_model"], model);
        assert_eq!(mcp["cost_model"], model);
        assert_eq!(cli["result"]["total_fees"], mcp["total_fees"]);
        let paid = mcp["total_fees"].as_str().unwrap();
        fees.push(paid.parse::<Decimal>().unwrap());
    }
    assert!(fees[1] > Decimal::ZERO && fees[1] < fees[0], "{fees:?}");
    std::fs::remove_dir_all(&home).unwrap();
}
