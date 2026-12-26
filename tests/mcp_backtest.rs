//! `run_backtest` of the AI server gives the numbers of `stockwise backtest`, also for several
//! symbols. Both are the real program, with the same saved prices. Offline.
#![cfg(unix)]

mod offline;

use offline::offline;
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use std::io::{BufRead, BufReader, Lines, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use stockwise_types::{Bar, Dividend, InstrumentId, Price};
use stockwise_vault::{SegmentKind, Vault};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
/// 2023-01-01.
const FIRST_DAY: i64 = 19_358;
const DAYS: i64 = 900;
const FROM: &str = "2023-12-01";
const TO: &str = "2025-06-01";

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Home {
    fn new(tag: &str) -> Self {
        let home = std::env::temp_dir().join(format!("stockwise-mcp-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let data = if cfg!(target_os = "macos") {
            "Library/Application Support"
        } else {
            ".local/share"
        };
        let vault = Vault::open(&home.join(data).join("stockwise/vault")).unwrap();
        for (n, symbol) in ["AAPL", "MSFT", "JNJ", "JPM", "INFY.NS", "^GSPC", "^SP500TR"]
            .into_iter()
            .enumerate()
        {
            save_history(&vault, symbol, i64::try_from(n).unwrap());
        }
        Self(home)
    }

    /// A strategy file of `rules`.
    fn file(&self, name: &str, rules: &str) -> String {
        let file = self.0.join(name);
        let text = format!("name = 'other'\nkind = 'rules'\norder_qty = '1'\n{rules}");
        std::fs::write(&file, text).unwrap();
        file.to_str().unwrap().into()
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
        command
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env_remove("STOCKWISE_DATA_DIR")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME");
        // Nothing may be downloaded.
        offline(&mut command);
        command
    }

    fn cli(&self, strategy: &str, symbols: &str, options: &[&str]) -> Result<Value, String> {
        let out = self
            .command()
            .args(["--json", "backtest", strategy, "--symbols", symbols])
            .args(["--from", FROM, "--to", TO])
            .args(options)
            .output()
            .unwrap();
        if out.status.success() {
            Ok(serde_json::from_slice(&out.stdout).unwrap())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).into())
        }
    }
}

/// Prices that go up and down at another pace for each symbol, and a dividend every quarter.
fn save_history(vault: &Vault, symbol: &str, n: i64) {
    let id: InstrumentId = symbol.parse().unwrap();
    let price = |v: i64| Price::try_new(Decimal::from(v)).unwrap();
    let bars: Vec<Bar> = (0..DAYS)
        .map(|day| {
            let length = 50 + 14 * n;
            let close = 100 + 20 * n + (day % length - length / 2).abs() + day / (20 + n);
            Bar {
                instrument: id.clone(),
                open_ts_ns: (FIRST_DAY + day) * DAY_NS,
                close_ts_ns: (FIRST_DAY + day + 1) * DAY_NS - 1,
                open: price(close - 1),
                high: price(close + 2),
                low: price(close - 2),
                close: price(close),
                volume: Decimal::from(2_000 + 100 * (day % 7)),
            }
        })
        .collect();
    let dividends: Vec<Dividend> = (1..10)
        .filter(|_| !symbol.starts_with('^'))
        .map(|quarter| Dividend {
            instrument: id.clone(),
            ex_ns: (FIRST_DAY + 90 * quarter + n) * DAY_NS,
            amount: Decimal::ONE,
        })
        .collect();
    let kind = SegmentKind::Bars1d;
    let all = (FIRST_DAY * DAY_NS, (FIRST_DAY + DAYS) * DAY_NS);
    vault.write_bars(&id, kind, &bars).unwrap();
    vault.add_coverage(&id, kind, all.0, all.1).unwrap();
    vault
        .replace_dividends(&id, kind, all, &dividends, all)
        .unwrap();
}

/// `stockwise mcp`, as an AI app starts it.
struct Server {
    process: Child,
    input: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    next: u32,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Server {
    fn start(home: &Home) -> Self {
        let mut process = home
            .command()
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut server = Self {
            input: process.stdin.take().unwrap(),
            lines: BufReader::new(process.stdout.take().unwrap()).lines(),
            process,
            next: 0,
        };
        let client = json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "0" },
        });
        server.ask("initialize", client);
        let ready = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        writeln!(server.input, "{ready}").unwrap();
        server
    }

    fn ask(&mut self, method: &str, params: Value) -> Value {
        let request =
            json!({ "jsonrpc": "2.0", "id": self.next, "method": method, "params": params });
        self.next += 1;
        writeln!(self.input, "{request}").unwrap();
        serde_json::from_str(&self.lines.next().unwrap().unwrap()).unwrap()
    }

    fn backtest(&mut self, strategy: &str, options: Value) -> Result<Value, String> {
        let mut args = json!({ "strategy": strategy, "from": FROM, "to": TO });
        let map = args.as_object_mut().unwrap();
        map.extend(options.as_object().unwrap().clone());
        let answer = self.ask(
            "tools/call",
            json!({ "name": "run_backtest", "arguments": args }),
        );
        let result = &answer["result"];
        let content = result["structuredContent"].clone();
        if result["isError"] == true {
            return Err(content["error"].as_str().unwrap().into());
        }
        assert!(content.is_object(), "{answer}");
        Ok(content)
    }
}

fn example(name: &str) -> String {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/strategies");
    file.join(name).to_str().unwrap().into()
}

/// Everything the command reports is in the answer of the tool, with the same value.
fn assert_same(cli: &Value, tool: &Value) {
    let mut want: Map<String, Value> = cli.as_object().unwrap().clone();
    let result = want.remove("result").unwrap();
    want.extend(result.as_object().unwrap().clone());
    // The tool leaves these out: one is too long for an AI app, the other is `refused` in short.
    for left_out in ["equity_curve", "reject_reasons"] {
        assert!(want.remove(left_out).is_some(), "{left_out}");
    }
    // The tool does not name the source of its prices and the last bar yet (issue 338).
    for not_yet in ["source", "last_bar"] {
        assert!(want.remove(not_yet).is_some(), "{not_yet}");
        assert!(tool.get(not_yet).is_none(), "compare `{not_yet}` as well");
    }
    for (command, tool) in [("bars", "bar_count"), ("walk_forward", "walkforward")] {
        if let Some(value) = want.remove(command) {
            want.insert(tool.into(), value);
        }
    }
    for (key, value) in want {
        assert_eq!(tool[&key], value, "{key}");
    }
}

#[test]
fn a_basket_and_several_symbols_give_the_numbers_of_the_command() {
    let home = Home::new("symbols");
    let mut server = Server::start(&home);

    let basket = example("quarterly_basket.toml");
    let symbols = "MSFT,AAPL,JPM,JNJ";
    let cli = home.cli(&basket, symbols, &[]).unwrap();
    let tool = server
        .backtest(&basket, json!({ "symbols": symbols }))
        .unwrap();
    assert!(tool["fill_count"].as_u64().unwrap() > 8, "{tool}");
    assert!(!tool["dividend_payments"].as_array().unwrap().is_empty());
    assert!(tool["index"].is_object(), "{}", tool["index_note"]);
    assert_same(&cli, &tool);
    assert_eq!(chosen_today(&tool["warnings"].to_string()), 1);
    // For a reader and on the saved page too, once each.
    let page = home.0.join("page.html");
    let args = ["backtest", &basket, "--symbols", symbols, "--from", FROM];
    let out = home
        .command()
        .args(args)
        .arg("--report")
        .arg(&page)
        .output();
    let text = String::from_utf8(out.unwrap().stdout).unwrap();
    for shown in [text, std::fs::read_to_string(page).unwrap()] {
        assert_eq!(chosen_today(&shown), 1, "{shown}");
    }

    let sma = example("sma.toml");
    let options = [
        "--walkforward",
        "--cpcv",
        "--monte-carlo",
        "50",
        "--dividends",
        "off",
        "--max-volume",
        "2%",
    ];
    // One share under two names is one share.
    let cli = home
        .cli(&sma, "MSFT,AAPL,JNJ,YAHOO:AAPL", &options)
        .unwrap();
    let options = json!({
        "symbols": " MSFT, AAPL,JNJ,YAHOO:AAPL",
        "walkforward": true,
        "cpcv": true,
        "monte_carlo": 50,
        "dividends": "off",
        "max_volume": "2%",
    });
    let tool = server.backtest(&sma, options).unwrap();
    assert!(tool["cpcv"]["pbo"].is_object(), "{}", tool["cpcv"]);
    assert!(tool["walkforward"]["folds"].is_array());
    assert_same(&cli, &tool);

    for (strategy, symbols, why) in [
        (&sma, "AAPL,INFY.NS", "cannot mix instruments"),
        (&basket, "AAPL,MSFT", "max_position_weight_pct"),
    ] {
        let cli = home.cli(strategy, symbols, &[]).unwrap_err();
        assert!(cli.contains(why), "{cli}");
        let options = json!({ "symbols": symbols });
        let tool = server.backtest(strategy, options).unwrap_err();
        assert!(tool.contains(why), "{tool}");
    }
    for unclear in [
        json!({}),
        json!({ "symbols": "," }),
        json!({ "symbol": "AAPL", "symbols": "AAPL,MSFT" }),
    ] {
        let why = server.backtest(&sma, unclear.clone()).unwrap_err();
        assert!(why.contains("`symbols`"), "{unclear}: {why}");
    }
    let one = server.backtest(&sma, json!({ "symbol": "AAPL" })).unwrap();
    assert_same(&home.cli(&sma, "AAPL", &[]).unwrap(), &one);
    assert_eq!(chosen_today(&one.to_string()), 0, "one share is no list");
}

/// How often `text`, whose lines may be wrapped, says that the list of symbols is from today.
fn chosen_today(text: &str) -> usize {
    let words: Vec<&str> = text.split_whitespace().collect();
    words
        .join(" ")
        .matches("list of symbols was chosen today")
        .count()
}

#[test]
fn rules_that_look_at_another_symbol_give_the_numbers_of_the_command() {
    let home = Home::new("other");
    let mut server = Server::start(&home);

    let rules = "entry = ['close of ^GSPC > sma(20) of ^GSPC']\n\
                 exit = ['close of ^GSPC < sma(20) of ^GSPC']\nexit_after_bars = 15";
    let file = home.file("follow.toml", rules);
    let options = ["--walkforward", "--cpcv"];
    let cli = home.cli(&file, "MSFT,AAPL", &options).unwrap();
    let options = json!({ "symbols": "MSFT,AAPL", "walkforward": true, "cpcv": true });
    let tool = server.backtest(&file, options).unwrap();
    assert!(tool["fill_count"].as_u64().unwrap() > 8, "{tool}");
    assert!(tool["walkforward"]["folds"].is_array(), "{tool}");
    assert!(tool["cpcv"]["pbo"].is_object(), "{}", tool["cpcv"]);
    assert_eq!(tool["symbol"], "AUTO:MSFT,AUTO:AAPL");
    assert_same(&cli, &tool);

    // The index is saved from 334 days before the test on.
    let slow = home.file(
        "slow.toml",
        "entry = ['close of ^GSPC > sma(400) of ^GSPC']\nexit = ['close < 1']",
    );
    let cli = home.cli(&slow, "AAPL", &[]).unwrap();
    let tool = server.backtest(&slow, json!({ "symbol": "AAPL" })).unwrap();
    let warnings = tool["warnings"].to_string();
    assert!(
        warnings.contains("need 400 bars of ^GSPC and it has 334"),
        "{warnings}"
    );
    assert_same(&cli, &tool);

    for (symbol, why) in [
        ("^FTSE", "no prices for ^FTSE, which the rules look at"),
        ("NSE-RAW:INFY", "holds prices as traded, without splits"),
    ] {
        let rules = format!("entry = ['close of {symbol} > 1']\nexit = ['close < 1']");
        let file = home.file("refused.toml", &rules);
        let cli = home.cli(&file, "AAPL", &[]).unwrap_err();
        assert!(cli.contains(why), "{cli}");
        let tool = server
            .backtest(&file, json!({ "symbol": "AAPL" }))
            .unwrap_err();
        assert!(tool.contains(why), "{tool}");
    }
}
