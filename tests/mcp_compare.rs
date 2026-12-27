//! `compare_paper_run` of the AI server says what `stockwise compare` says. Both are the real program,
//! with the same saved prices, paper account and history of `run`. Offline.
#![cfg(unix)]

mod offline;

use offline::offline;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use stockwise_engine::{CostModel, PaperBackplane};
use stockwise_types::{
    Bar, Currency, InstrumentId, Money, OrderIntent, OrderType, Price, Qty, RiskLimits, Side,
    TimeInForce,
};
use stockwise_vault::{SegmentKind, Vault};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
/// 2023-01-01.
const FIRST_DAY: i64 = 19_358;
const DAYS: i64 = 200;
/// `run` was on from this day of the prices to that one, and could trade on none of them.
const RUN: (i64, i64) = (40, 190);

/// Buys on each day without a position and sells a day later.
const EACH: &str = "name = \"each\"\nkind = \"rules\"\norder_qty = \"1\"\nentry = [\"close > 0\"]\n\
                    exit = [\"close < 0.01\"]\nexit_after_bars = 1\n";

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Home {
    fn data(&self) -> PathBuf {
        let data = if cfg!(target_os = "macos") {
            "Library/Application Support"
        } else {
            ".local/share"
        };
        self.0.join(data).join("stockwise")
    }

    /// An empty home folder, with prices of AAPL.
    fn new(tag: &str) -> Self {
        let home = format!("stockwise-mcp-run-{tag}-{}", std::process::id());
        let home = Self(std::env::temp_dir().join(home));
        let _ = std::fs::remove_dir_all(&home.0);
        std::fs::create_dir_all(home.data()).unwrap();
        let vault = Vault::open(&home.data().join("vault")).unwrap();
        let id: InstrumentId = "AAPL".parse().unwrap();
        let price = |v: i64| Price::try_new(Decimal::from(v)).unwrap();
        let bars: Vec<Bar> = (0..DAYS)
            .map(|day| {
                let close = 100 + (day % 50 - 25).abs();
                Bar {
                    instrument: id.clone(),
                    open_ts_ns: (FIRST_DAY + day) * DAY_NS,
                    close_ts_ns: (FIRST_DAY + day + 1) * DAY_NS - 1,
                    open: price(close - 1),
                    high: price(close + 2),
                    low: price(close - 2),
                    close: price(close),
                    volume: Decimal::from(100_000),
                }
            })
            .collect();
        vault.write_bars(&id, SegmentKind::Bars1d, &bars).unwrap();
        home
    }

    /// A paper account with one order by hand, and a `run` of [`EACH`] that got its prices too late.
    fn with_run(self) -> Self {
        let mut paper = PaperBackplane::open(&self.data().join("paper.db")).unwrap();
        let cash = Money::new(Decimal::from(100_000), Currency::USD);
        paper.ensure_currency_cash(cash).unwrap();
        let price = Price::try_new(Decimal::from(100)).unwrap();
        let by_hand = OrderIntent::Submit {
            client_order_id: "by-hand".into(),
            instrument: "AAPL".parse().unwrap(),
            side: Side::Buy,
            qty: Qty::new(Decimal::ONE),
            order_type: OrderType::Market,
            tif: TimeInForce::Day,
        };
        let limits = RiskLimits {
            max_order_notional: Decimal::from(100_000),
            max_position_weight_pct: Decimal::from(25),
            max_daily_loss: Decimal::from(5_000),
            kill_switch_armed: false,
        };
        paper
            .execute_order(&by_hand, price, Currency::USD, &CostModel::none(), &limits)
            .unwrap();
        drop(paper);

        let at = |day: i64| (FIRST_DAY + day) * DAY_NS + DAY_NS / 2;
        let mut lines = vec![json!({ "start": {
            "started_ns": at(RUN.0),
            "strategy": "each.toml",
            "name": "each",
            "file": EACH,
            "params": "no windows exit_after_bars=1",
            "size": null,
            "symbols": ["AUTO:AAPL"],
            "resolution": "1d",
            "risk": limits,
        } })];
        lines.extend((RUN.0..RUN.1).map(|day| {
            json!({ "bar": {
                "symbol": "AUTO:AAPL",
                "open_ns": (FIRST_DAY + day) * DAY_NS,
                "close_ns": (FIRST_DAY + day + 1) * DAY_NS - 1,
                "traded": false,
            } })
        }));
        lines.push(json!({ "stop": { "at_ns": at(RUN.1) } }));
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        let history = self.data().join("run-history");
        std::fs::create_dir_all(&history).unwrap();
        std::fs::write(history.join("1-1.jsonl"), text).unwrap();
        self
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

    /// What the command prints, and what it says about the prices beside that.
    fn cli(&self, args: &[&str]) -> Result<(Value, String), String> {
        let out = self
            .command()
            .args(["--json", "compare"])
            .args(args)
            .output()
            .unwrap();
        let said = String::from_utf8(out.stderr).unwrap();
        if out.status.success() {
            Ok((serde_json::from_slice(&out.stdout).unwrap(), said))
        } else {
            Err(said)
        }
    }

    fn tool(&self, arguments: Value) -> Result<Value, String> {
        self.tool_after(|| {}, arguments)
    }

    /// The answer of a server that was already on when `change` happened.
    fn tool_after(&self, change: impl FnOnce(), arguments: Value) -> Result<Value, String> {
        let mut process = self
            .command()
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = process.stdin.take().unwrap();
        let mut lines = BufReader::new(process.stdout.take().unwrap()).lines();
        let mut ask = |method: &str, params: Value| -> Value {
            let request = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
            writeln!(input, "{request}").unwrap();
            serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap()
        };
        ask(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0" },
            }),
        );
        change();
        let answer = ask(
            "tools/call",
            json!({ "name": "compare_paper_run", "arguments": arguments }),
        );
        drop(input);
        process.wait().unwrap();
        let content = answer["result"]["structuredContent"].clone();
        match content["error"].as_str() {
            Some(why) => Err(why.into()),
            None => Ok(content),
        }
    }
}

#[test]
fn a_run_is_compared_as_by_the_command_and_the_account_is_not_changed() {
    let home = Home::new("same").with_run();
    let account = home.data().join("paper.db");
    let before = std::fs::read(&account).unwrap();
    let (mut cli, said) = home.cli(&["each", "--symbols", "AAPL"]).unwrap();
    let mut tool = home
        .tool(json!({ "strategy": "each", "symbols": " AAPL," }))
        .unwrap();
    assert_eq!(std::fs::read(&account).unwrap(), before);

    // The saved prices could not be brought up to date, and both say so.
    let notes = tool["data_notes"].take().to_string();
    for words in ["AAPL", "using saved bars up to 2023-07-10"] {
        assert!(said.contains(words), "{said}");
        assert!(notes.contains(words), "{notes}");
    }
    let notes = tool["notes"].to_string();
    assert!(
        notes.contains("not known whether AAPL was split"),
        "{notes}"
    );
    assert!(tool["disclaimer"].is_string());
    let note = tool["note"].as_str().unwrap();
    assert!(note.contains("Neither predicts later results"), "{note}");

    // Only the newest trades are listed, and all are counted.
    let (all, few) = (&mut cli["markets"][0], &mut tool["markets"][0]);
    let trades = all["only_backtest"].as_array_mut().unwrap();
    let count = trades.len();
    assert!(count > 100, "{count}");
    trades.drain(..count - 50);
    assert!(
        trades[0]["reason"].as_str().unwrap().contains("too late"),
        "{}",
        trades[0]
    );
    assert_eq!(few["only_backtest_count"], count);
    assert_eq!(few["only_run_count"], 0);
    let note = few["only_backtest_note"].as_str().unwrap();
    assert!(note.contains(&format!("50 of {count}")), "{note}");
    let few = few.as_object_mut().unwrap();
    few.retain(|key, _| !key.ends_with("_count") && !key.ends_with("_note"));
    assert!(few["too_few_trades"].as_str().unwrap().contains("Too few"));

    let tool = tool.as_object_mut().unwrap();
    tool.retain(|key, _| !["data_notes", "note", "disclaimer"].contains(&key.as_str()));
    assert_eq!(&*tool, cli.as_object().unwrap());
}

#[test]
fn what_cannot_be_compared_is_refused_as_by_the_command() {
    let home = Home::new("refused");
    let why = home.tool(json!({ "strategy": "each" })).unwrap_err();
    assert!(why.contains("has not traded `each` yet"), "{why}");
    assert!(
        !home.data().join("paper.db").exists(),
        "asking makes no account"
    );

    let home = home.with_run();
    for (options, arguments, why) in [
        (
            vec!["breakout"],
            json!({ "strategy": "breakout" }),
            "It has traded `each`",
        ),
        (
            vec!["each", "--symbols", "MSFT"],
            json!({ "strategy": "each", "symbols": "MSFT" }),
            "has not traded `each` like that",
        ),
        (
            vec!["each", "--from", "2026-13-01"],
            json!({ "strategy": "each", "from": "2026-13-01" }),
            "2026-13-01",
        ),
    ] {
        let cli = home.cli(&options).unwrap_err();
        assert!(cli.contains(why), "{cli}");
        let tool = home.tool(arguments).unwrap_err();
        assert!(tool.contains(why), "{tool}");
    }
    // It may not be used to look into files.
    let secret = home.0.join("secret.txt");
    std::fs::write(&secret, "name = 'hidden'").unwrap();
    let ask = || {
        home.tool(json!({ "strategy": secret.to_str().unwrap() }))
            .unwrap_err()
    };
    let there = ask();
    std::fs::remove_file(&secret).unwrap();
    assert_eq!(there, ask(), "it says whether a file exists");
    assert!(there.contains("has not traded"), "{there}");

    // The file that `run` read is damaged now. Its text was saved, so both still compare.
    std::fs::write(home.0.join("each.toml"), "name = ").unwrap();
    let (cli, _) = home.cli(&["each.toml"]).unwrap();
    let tool = home.tool(json!({ "strategy": "each.toml" })).unwrap();
    assert_eq!(tool["bars"], cli["bars"]);

    // Other charges in the settings than `run` had.
    let settings = home.0.join("stockwise.toml");
    let change = || std::fs::write(&settings, "charges = \"zerodha\"\n").unwrap();
    let tool = home.tool_after(change, json!({ "strategy": "each" }));
    let tool = tool.unwrap();
    let notes = tool["notes"].to_string();
    assert!(notes.contains("`charges` setting has changed"), "{notes}");
}
