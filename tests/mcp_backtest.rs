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
        let home = Self(home);
        let vault = Vault::open(&home.vault()).unwrap();
        for (n, symbol) in ["AAPL", "MSFT", "JNJ", "JPM", "INFY.NS", "^GSPC", "^SP500TR"]
            .into_iter()
            .enumerate()
        {
            save_history(&vault, symbol, i64::try_from(n).unwrap());
        }
        home
    }

    fn vault(&self) -> PathBuf {
        let data = if cfg!(target_os = "macos") {
            "Library/Application Support"
        } else {
            ".local/share"
        };
        self.0.join(data).join("stockwise/vault")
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
        self.cli_between((FROM, TO), strategy, symbols, options)
    }

    fn cli_between(
        &self,
        (from, to): (&str, &str),
        strategy: &str,
        symbols: &str,
        options: &[&str],
    ) -> Result<Value, String> {
        let out = self
            .command()
            .args(["--json", "backtest", strategy, "--symbols", symbols])
            .args(["--from", from, "--to", to])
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

/// The minutes of the weekdays of eight weeks from 3 June 2024 on.
fn save_minutes(home: &Home, symbol: &str, n: i64) {
    const MINUTE_NS: i64 = DAY_NS / 1_440;
    const MONDAY: i64 = 19_877;
    let vault = Vault::open(&home.vault()).unwrap();
    let id: InstrumentId = symbol.parse().unwrap();
    let price = |v: i64| Price::try_new(Decimal::from(v)).unwrap();
    let bars: Vec<Bar> = (0..40 * 390)
        .map(|minute| {
            let day = MONDAY + minute / 390 / 5 * 7 + minute / 390 % 5;
            // New York opens at 13:30 UTC in summer.
            let open_ts_ns = day * DAY_NS + (13 * 60 + 30 + minute % 390) * MINUTE_NS;
            let length = 1_100 + 90 * n;
            let close = 500 + (minute % length - length / 2).abs() / 10 + minute % 3;
            Bar {
                instrument: id.clone(),
                open_ts_ns,
                close_ts_ns: open_ts_ns + MINUTE_NS - 1,
                open: price(close - 1),
                high: price(close + 2),
                low: price(close - 2),
                close: price(close),
                volume: Decimal::from(2_000 + minute % 7),
            }
        })
        .collect();
    let kind = SegmentKind::Bars1m;
    let all = ((MONDAY - 200) * DAY_NS, (MONDAY + 60) * DAY_NS);
    vault.write_bars(&id, kind, &bars).unwrap();
    vault.add_coverage(&id, kind, all.0, all.1).unwrap();
    vault.replace_dividends(&id, kind, all, &[], all).unwrap();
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

/// A signal shows what a rule says. It is no try that a later test has to count.
#[test]
fn a_look_at_signals_adds_nothing_to_the_list_of_tests() {
    let home = Home::new("signals-list");
    let list = home.vault().with_file_name("tested.jsonl");
    let mut server = Server::start(&home);
    let mut call = |name: &str, arguments: Value| {
        let answer = server.ask(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        );
        assert_ne!(answer["result"]["isError"], true, "{answer}");
        answer["result"]["structuredContent"].clone()
    };
    let checked = call(
        "check_signals",
        json!({ "strategy": "sma-cross", "symbols": "AAPL,MSFT" }),
    );
    assert_eq!(checked["shares"].as_array().unwrap().len(), 2, "{checked}");
    call("get_saved_signals", json!({ "score": true }));
    assert!(!list.exists());
    let test = json!({ "strategy": "sma-cross", "symbol": "AAPL", "from": FROM, "to": TO });
    call("run_backtest", test);
    assert_eq!(std::fs::read_to_string(&list).unwrap().lines().count(), 1);
}

/// A rule that sells short, as a file for the command and as a text for the AI app.
#[test]
fn a_short_rule_from_the_chat_gives_the_numbers_of_the_command() {
    let home = Home::new("short-text");
    let mut server = Server::start(&home);
    let text = "name = 'down'\nkind = 'rules'\nsize = '20%'\nside = 'short'\nborrow_rate = '6%'\n\
                entry = ['close < sma(20)']\nexit = ['close > sma(20)']\ntrailing_stop_pct = '9'\n";
    let path = home.0.join("down.toml");
    std::fs::write(&path, text).unwrap();
    let path = path.to_str().unwrap();
    for (symbols, options, more) in [
        ("AAPL,MSFT", &[][..], json!({ "symbols": "AAPL,MSFT" })),
        (
            "JPM,JNJ",
            &["--resolution", "1w"][..],
            json!({ "symbols": "JPM,JNJ", "resolution": "1w" }),
        ),
    ] {
        let cli = home.cli(path, symbols, options).unwrap();
        let tool = server.backtest(text, more).unwrap();
        assert!(cli["result"]["short"].is_object(), "{cli}");
        assert!(tool["fill_count"].as_u64().unwrap() > 4, "{tool}");
        assert_same(&cli, &tool);
    }
    let cli = home.cli(path, "INFY.NS", &[]).unwrap_err();
    let tool = server.backtest(text, json!({ "symbol": "INFY.NS" }));
    let why = tool.unwrap_err();
    assert!(cli.contains("INFY") && why.contains("INFY"), "{cli} {why}");
}

/// `report` without `key` in its walk-forward windows, all of which have it.
fn without(report: &Value, key: &str) -> Value {
    let mut report = report.clone();
    if let Some(folds) = report["walk_forward"]["folds"].as_array_mut() {
        for fold in folds {
            for part in ["in_sample", "out_of_sample"] {
                let part = fold[part].as_object_mut().unwrap();
                assert!(part.remove(key).is_some(), "{key}");
            }
        }
    }
    report
}

/// Everything the command reports is in the answer of the tool, with the same value.
fn assert_same(cli: &Value, tool: &Value) {
    let cli = if cli.get("walk_forward").is_some() {
        without(cli, "equity_curve")
    } else {
        cli.clone()
    };
    let mut want: Map<String, Value> = cli.as_object().unwrap().clone();
    let result = want.remove("result").unwrap();
    want.extend(result.as_object().unwrap().clone());
    // The tool leaves these out: two are too long for an AI app, and the last is `refused` in short.
    for left_out in ["equity_curve", "breakdown", "reject_reasons"] {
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

/// The days of `symbol`, with sessions in New York on weekdays or the whole of every day.
fn save_days(vault: &Vault, symbol: &str, n: i64, coin: bool) {
    const HALF_HOUR_NS: i64 = DAY_NS / 48;
    let id: InstrumentId = symbol.parse().unwrap();
    let price = |v: i64| Price::try_new(Decimal::from(v)).unwrap();
    let (from, to) = if coin { (0, 48) } else { (29, 42) };
    let bars: Vec<Bar> = (FIRST_DAY..FIRST_DAY + DAYS)
        // 1970-01-01 was a Thursday.
        .filter(|day| coin || (day + 3) % 7 < 5)
        .map(|day| {
            let length = 50 + 14 * n;
            let close = 100 + 20 * n + (day % length - length / 2).abs();
            Bar {
                instrument: id.clone(),
                open_ts_ns: day * DAY_NS + from * HALF_HOUR_NS,
                close_ts_ns: day * DAY_NS + to * HALF_HOUR_NS - 1,
                open: price(close - 1),
                high: price(close + 2),
                low: price(close - 2),
                close: price(close),
                volume: Decimal::from(200_000),
            }
        })
        .collect();
    let kind = SegmentKind::Bars1d;
    let all = (FIRST_DAY * DAY_NS, (FIRST_DAY + DAYS) * DAY_NS);
    vault.write_bars(&id, kind, &bars).unwrap();
    vault.add_coverage(&id, kind, all.0, all.1).unwrap();
    vault.replace_dividends(&id, kind, all, &[], all).unwrap();
}

/// The example with funds and a coin. Each part pays its own charges, for a reader, on the saved page and for an
/// AI app.
#[test]
fn a_coin_beside_shares_gives_the_numbers_of_the_command() {
    let home = Home::new("coin");
    let vault = Vault::open(&home.vault()).unwrap();
    for (n, symbol) in (0..).zip(["VTI", "VXUS", "BND"]) {
        save_days(&vault, symbol, n, false);
    }
    save_days(&vault, "COINBASE:BTC-USD", 3, true);
    let basket = example("funds_and_coin.toml");
    let symbols = "VTI,VXUS,BND,COINBASE:BTC-USD";
    let options = ["--walkforward", "--cpcv", "--monte-carlo", "50"];
    let mut cli = home.cli(&basket, symbols, &options).unwrap();
    let options =
        json!({ "symbols": symbols, "walkforward": true, "cpcv": true, "monte_carlo": 50 });
    let tool = Server::start(&home).backtest(&basket, options).unwrap();
    let weekends = cli["result"]["coins_only"].as_array().unwrap().len();
    assert!(weekends > 150, "{weekends}");
    assert!(tool.get("coins_only").is_none());
    // Too long for an AI app, like the account on each day.
    let left_out = |part: &mut Value| part.as_object_mut().unwrap().remove("coins_only");
    left_out(&mut cli["result"]);
    for fold in cli["walk_forward"]["folds"].as_array_mut().unwrap() {
        for part in ["in_sample", "out_of_sample"] {
            left_out(&mut fold[part]);
        }
    }
    assert_same(&cli, &tool);
    let fees = tool["fees_by_model"].as_object().unwrap();
    assert_eq!(fees.keys().collect::<Vec<_>>(), ["crypto-bps", "us-zero"]);
    assert_eq!(fees["crypto-bps"], tool["total_fees"]);
    assert_eq!(fees["us-zero"], "0");

    let page = home.0.join("page.html");
    let out = (home.command())
        .args(["backtest", &basket, "--symbols", symbols])
        .args(["--from", FROM, "--to", TO, "--report"])
        .arg(&page)
        .output();
    let text = String::from_utf8(out.unwrap().stdout).unwrap();
    let page = std::fs::read_to_string(page).unwrap();
    for shown in [&text, &page] {
        // One line of the terminal can end anywhere between two words.
        let shown = shown.split_whitespace().collect::<Vec<_>>().join(" ");
        for part in [
            "only coins had a new price at",
            "us-zero 0.00",
            "0.05% (us-zero) or 0.10% (crypto-bps) and more",
        ] {
            assert!(shown.contains(part), "{part}: {shown}");
        }
    }
    assert!(
        page.contains("us-zero: no commission; crypto-bps: fee 0.1"),
        "{page}"
    );
    let list = home.command().args(["--json", "tested"]).output().unwrap();
    let list = String::from_utf8(list.stdout).unwrap();
    assert!(list.contains("us-zero and crypto-bps"), "{list}");

    // Their weeks end on different days.
    let weeks = home
        .cli(&basket, symbols, &["--resolution", "1w"])
        .unwrap_err();
    assert!(weeks.contains("daily or shorter bars"), "{weeks}");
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
        "--price-limits",
        "off",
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
        "price_limits": "off",
    });
    let tool = server.backtest(&sma, options).unwrap();
    assert!(tool["cpcv"]["pbo"].is_object(), "{}", tool["cpcv"]);
    assert!(tool["walkforward"]["folds"].is_array());
    assert_same(&cli, &tool);
    assert_eq!(tool["fill_model"]["price_limits"], false, "{tool}");

    for (strategy, symbols, why) in [
        (&sma, "AAPL,INFY.NS", "cannot mix currencies"),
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
        // While the exchanges' own files are off, the command says that first.
        let off = symbol.starts_with("NSE-RAW:") && !stockwise_venues::feeds::bhavcopy::ENABLED;
        let cli_why = if off { "are off in this version" } else { why };
        assert!(cli.contains(cli_why), "{cli}");
        let tool = server
            .backtest(&file, json!({ "symbol": "AAPL" }))
            .unwrap_err();
        assert!(tool.contains(why), "{tool}");
    }
}

/// `backtest` with several strategies, from the command and from the tool.
#[test]
fn several_strategies_and_a_size_give_the_numbers_of_the_command() {
    let home = Home::new("strategies");
    let mut server = Server::start(&home);
    let dip = home.file(
        "dip.toml",
        "entry = ['rsi(14) < 45']\nexit = ['rsi(14) > 55']",
    );
    let compare = |symbols: &str, extra: &[&str]| -> Result<Value, String> {
        let out = home
            .command()
            .args(["--json", "backtest", "sma-cross", "breakout", &dip])
            .args(["--symbols", symbols, "--from", FROM, "--to", TO])
            .args(extra)
            .output()
            .unwrap();
        if out.status.success() {
            Ok(serde_json::from_slice(&out.stdout).unwrap())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).into())
        }
    };
    let others = format!("breakout, {dip}");
    let checks = [
        "--walkforward",
        "--cpcv",
        "--monte-carlo",
        "50",
        "--size",
        "20%",
    ];
    for (one, symbols) in [("symbol", "AAPL"), ("symbols", "MSFT,AAPL")] {
        let cli = compare(symbols, &checks).unwrap();
        let options = json!({
            one: symbols,
            "compare_with": others,
            "size": "20%",
            "walkforward": true,
            "cpcv": true,
            "monte_carlo": 50,
        });
        let tool = server.backtest("sma-cross", options).unwrap();
        for together in [
            "highest_sharpe",
            "walk_forward_choice",
            "monte_carlo_first_pct",
            "cpcv",
        ] {
            assert!(!cli[together].is_null(), "{together}");
            assert_eq!(tool[together], cli[together], "{together}");
        }
        assert_eq!(tool["highest_sharpe"]["tries"], 3);
        let (cli, reports) = (&cli["strategies"], &tool["strategies"]);
        assert_eq!(reports.as_array().unwrap().len(), 3);
        for (cli, one) in cli
            .as_array()
            .unwrap()
            .iter()
            .zip(reports.as_array().unwrap())
        {
            // What is the same for all is said once, and the fills are only counted.
            assert!(one.get("fills").is_none());
            assert_eq!(
                one["fill_count"].as_u64().unwrap() as usize,
                cli["result"]["fills"].as_array().unwrap().len()
            );
            let mut whole = one.as_object().unwrap().clone();
            whole.insert("fills".into(), cli["result"]["fills"].clone());
            for shared in ["symbol", "bar_count"] {
                whole.insert(shared.into(), tool[shared].clone());
            }
            assert_same(&without(cli, "fills"), &Value::Object(whole));
        }
        assert!(tool["disclaimer"].is_string() && tool["note"].is_string());
    }

    // Fewer than five days, as the command refuses.
    let short = json!({ "symbol": "AAPL", "size": "15%", "from": "2025-05-30" });
    let why = server.backtest(&dip, short).unwrap_err();
    assert!(why.contains("insufficient bars"), "{why}");

    // A size alone, which also replaces the one in a file.
    let cli = home.cli(&dip, "AAPL", &["--size", "15%"]).unwrap();
    let tool = server
        .backtest(&dip, json!({ "symbol": "AAPL", "size": "15%" }))
        .unwrap();
    assert!(tool["fill_count"].as_u64().unwrap() > 2, "{tool}");
    assert_same(&cli, &tool);

    // More than the risk limits allow, a name twice, and a basket with a size.
    let basket = example("quarterly_basket.toml");
    let twice = home.file("twice.toml", "entry = ['close > 1']\nexit = ['close < 1']");
    for (strategy, options, extra, why) in [
        (
            &dip,
            json!({ "symbol": "AAPL", "size": "60%" }),
            vec!["--size", "60%"],
            "max_position_weight_pct",
        ),
        (
            &dip,
            json!({ "symbol": "AAPL", "compare_with": twice }),
            vec![twice.as_str()],
            "two of the strategies are called `other`",
        ),
        (
            &basket,
            json!({ "symbols": "MSFT,AAPL,JPM,JNJ", "size": "20%" }),
            vec!["--size", "20%"],
            "takes its order sizes from the weights",
        ),
    ] {
        let cli = home.cli(strategy, "MSFT,AAPL,JPM,JNJ", &extra).unwrap_err();
        assert!(cli.contains(why), "{cli}");
        let tool = server.backtest(strategy, options).unwrap_err();
        assert!(tool.contains(why), "{tool}");
    }
    for (options, why) in [
        (
            json!({ "qty": "1", "size": "5%" }),
            "either `qty` or `size`",
        ),
        (json!({ "compare_with": "," }), "`compare_with`"),
        (
            json!({ "compare_with": "/etc/hosts" }),
            "neither a built-in",
        ),
    ] {
        let mut options = options;
        options["symbol"] = "AAPL".into();
        let tool = server.backtest("sma-cross", options).unwrap_err();
        assert!(tool.contains(why), "{tool}");
    }
}

/// The first bars of a month are gone: what follows goes on across a gap.
#[test]
fn a_gap_in_the_saved_prices_is_named_as_by_the_command() {
    let home = Home::new("gap");
    let data = if cfg!(target_os = "macos") {
        "Library/Application Support"
    } else {
        ".local/share"
    };
    let vault = Vault::open(&home.0.join(data).join("stockwise/vault")).unwrap();
    let id: InstrumentId = "GAPS".parse().unwrap();
    let mut bars = vault
        .read_bars(&"AAPL".parse().unwrap(), SegmentKind::Bars1d, 0, i64::MAX)
        .unwrap();
    let gap = (FIRST_DAY + 500) * DAY_NS..(FIRST_DAY + 540) * DAY_NS;
    bars.retain(|b| !gap.contains(&b.open_ts_ns));
    for bar in &mut bars {
        bar.instrument = id.clone();
    }
    vault.write_bars(&id, SegmentKind::Bars1d, &bars).unwrap();
    drop(vault);

    let args = ["--json", "backtest", "breakout", "--symbols", "GAPS"];
    let out = home
        .command()
        .args(args)
        .args(["--from", FROM, "--to", TO])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    let mut server = Server::start(&home);
    let tool = server
        .backtest("breakout", json!({ "symbol": "GAPS" }))
        .unwrap();
    let notes = tool["data_notes"].to_string();
    for words in ["there are no bars of", "across that gap"] {
        assert!(said.contains(words), "{said}");
        assert!(notes.contains(words), "{notes}");
    }
}

/// On weeks and on hours too, with the nights that borrowing costs in each.
#[test]
fn a_short_strategy_on_other_bar_sizes_gives_the_numbers_of_the_command() {
    let home = Home::new("short-sizes");
    for (symbol, n) in ["AAPL", "MSFT", "^GSPC", "^SP500TR"].iter().zip(0..) {
        save_minutes(&home, symbol, n);
    }
    let mut server = Server::start(&home);
    let file = home.file(
        "short.toml",
        "entry = ['sma(3) crosses below sma(8)']\nexit = ['sma(3) crosses above sma(8)']\n\
         side = 'short'\nborrow_rate = '40%'",
    );
    for (size, dates) in [
        ("1w", ("2024-03-01", TO)),
        ("1h", ("2024-06-17", "2024-07-12")),
    ] {
        let options = ["--resolution", size, "--walkforward"];
        let cli = home
            .cli_between(dates, &file, "AAPL,MSFT", &options)
            .unwrap();
        let options = json!({
            "symbols": "AAPL,MSFT", "resolution": size, "walkforward": true,
            "from": dates.0, "to": dates.1,
        });
        let tool = server.backtest(&file, options).unwrap();
        assert_same(&cli, &tool);
        assert_eq!(tool["fills"][0]["side"], "Sell", "{size} {tool}");
        let cost = tool["short"]["borrow_cost"].as_str().unwrap();
        let cost: rust_decimal::Decimal = cost.parse().unwrap();
        assert!(cost > rust_decimal::Decimal::ZERO, "{size}");
    }
}

#[test]
fn a_strategy_that_sells_short_gives_the_numbers_of_the_command() {
    let home = Home::new("short");
    let mut server = Server::start(&home);
    let short = |name: &str, more: &str| {
        let rules = "entry = ['rsi(14) > 55']\nexit = ['rsi(14) < 45']\nside = 'short'";
        home.file(name, &format!("{rules}\n{more}"))
    };
    let file = short("short.toml", "borrow_rate = '4%'\ntrailing_stop_pct = '8'");
    let cli = home
        .cli(&file, "MSFT,AAPL", &["--walkforward", "--cpcv"])
        .unwrap();
    let options = json!({ "symbols": "MSFT,AAPL", "walkforward": true, "cpcv": true });
    let tool = server.backtest(&file, options).unwrap();
    assert_same(&cli, &tool);
    assert_eq!(tool["fills"][0]["side"], "Sell", "{tool}");
    let cost: rust_decimal::Decimal = tool["short"]["borrow_cost"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(cost > rust_decimal::Decimal::ZERO);
    assert!(tool["warnings"].to_string().contains("sells short"));
    // One that buys has nothing of it.
    let sma = server
        .backtest(&example("sma.toml"), json!({ "symbol": "AAPL" }))
        .unwrap();
    assert!(sma["short"].is_null());

    let unpriced = short("unpriced.toml", "");
    for (file, symbol, why) in [
        (&file, "INFY.NS", "same day"),
        (&unpriced, "AAPL", "needs borrow_rate"),
    ] {
        let cli = home.cli(file, symbol, &[]).unwrap_err();
        assert!(cli.contains(why), "{cli}");
        let tool = server
            .backtest(file, json!({ "symbol": symbol }))
            .unwrap_err();
        assert!(tool.contains(why), "{tool}");
    }
}

#[test]
fn bars_of_other_sizes_give_the_numbers_of_the_command() {
    let home = Home::new("sizes");
    for (n, symbol) in ["AAPL", "MSFT", "^GSPC", "^SP500TR"]
        .into_iter()
        .enumerate()
    {
        save_minutes(&home, symbol, i64::try_from(n).unwrap());
    }
    let mut server = Server::start(&home);
    let sma = example("sma.toml");
    let quick = home.file(
        "quick.toml",
        "entry = ['sma(3) crosses above sma(8)']\nexit = ['sma(3) crosses below sma(8)']",
    );
    let filter = home.file(
        "filter.toml",
        "entry = ['close > sma(5)', 'close of MSFT > sma(5) of MSFT']\nexit = ['close < sma(5)']",
    );
    let weeks = ("2024-03-01", TO);
    let hours = ("2024-06-17", "2024-07-12");
    for (size, dates, symbols, count) in [
        // 65 weeks are whole between these days.
        ("1w", weeks, "AAPL,MSFT", 2 * 65),
        // Four weeks of five sessions of seven hours each.
        ("1h", hours, "AAPL", 140),
        ("30m", hours, "AAPL", 260),
        ("5m", hours, "AAPL,MSFT", 2 * 1_560),
    ] {
        for strategy in [&quick, &filter] {
            let options = ["--resolution", size, "--walkforward"];
            let cli = home
                .cli_between(dates, strategy, symbols, &options)
                .unwrap();
            let options = json!({
                "symbols": symbols, "resolution": size, "walkforward": true,
                "from": dates.0, "to": dates.1,
            });
            let tool = server.backtest(strategy, options).unwrap();
            assert_eq!(tool["bar_count"], count, "{size}");
            assert_eq!(tool["resolution"], size);
            assert!(tool["fill_count"].as_u64().unwrap() > 1, "{size} {tool}");
            assert!(tool["index"].is_object(), "{size} {}", tool["index_note"]);
            assert_same(&cli, &tool);
        }
    }
    // Both refuse what there are no minutes for, and a size that nobody has.
    for (size, from, why) in [
        ("1h", "2024-05-01", "the test was to begin on 2024-05-01"),
        ("1h", "2024-06-04", "hourly bars of"),
        ("4h", "2024-06-17", "4h"),
    ] {
        let dates = (from, hours.1);
        let options = ["--resolution", size];
        let cli = home.cli_between(dates, &sma, "AAPL", &options).unwrap_err();
        assert!(cli.contains(why), "{cli}");
        let options = json!({ "symbols": "AAPL", "resolution": size, "from": from, "to": hours.1 });
        let tool = server.backtest(&sma, options).unwrap_err();
        assert!(tool.contains(why), "{tool}");
    }
}

#[test]
fn a_loss_limit_of_the_settings_or_of_the_file_does_the_same_in_both() {
    let home = Home::new("loss");
    let rules = "entry = ['close > 1']\nexit = ['close < 1']\nexit_after_bars = 20\nmax_drawdown_pct = '0.5'\n";
    let own = home.file("own.toml", &rules.replace("order_qty", ""));
    std::fs::write(
        home.0.join("stockwise.toml"),
        "[risk]\nmax_drawdown_pct = \"0.05\"\n",
    )
    .unwrap();
    let mut server = Server::start(&home);
    for (strategy, pct) in [("sma-cross", "0.05"), (own.as_str(), "0.05")] {
        let cli = home.cli(strategy, "AAPL", &["--size", "20%"]).unwrap();
        let tool = json!({ "symbol": "AAPL", "size": "20%" });
        let tool = server.backtest(strategy, tool).unwrap();
        assert_same(&cli, &tool);
        let limit = &cli["loss_limit"];
        assert_eq!(limit["max_drawdown_pct"], pct, "{limit}");
        assert!(
            limit["reached_on"].is_string() && limit["best_day"].is_string(),
            "{limit}"
        );
        // Beside it is the result without the limit, which is that of the test without the setting.
        std::fs::rename(home.0.join("stockwise.toml"), home.0.join("off")).unwrap();
        if strategy == "sma-cross" {
            let free = home.cli(strategy, "AAPL", &["--size", "20%"]).unwrap();
            assert!(free.get("loss_limit").is_none());
            let without = &limit["without_limit"];
            assert_eq!(
                without["total_return_pct"],
                free["result"]["total_return_pct"]
            );
            assert_ne!(free["result"]["fills"], cli["result"]["fills"]);
        }
        std::fs::rename(home.0.join("off"), home.0.join("stockwise.toml")).unwrap();
    }
    let days = ["--from", FROM, "--to", TO, "--size", "20%"];
    let args = [&["backtest", "sma-cross", "--symbols", "AAPL"], &days[..]].concat();
    let text = home.command().args(args).output().unwrap();
    let text = String::from_utf8(text.stdout).unwrap();
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(flat.contains("Loss limit : reached on "), "{text}");
    assert!(flat.contains("Without the limit the return is "), "{text}");
    assert!(
        flat.contains("do not pick the number that fits best"),
        "{text}"
    );
}

#[test]
fn tests_of_an_ai_app_and_of_the_command_count_together() {
    let home = Home::new("log");
    let mut server = Server::start(&home);
    let options = json!({ "symbol": "AAPL", "qty": "3", "max_volume": "5%" });
    let tool = server.backtest("breakout", options).unwrap();
    assert_eq!(tool["tested_before"]["settings"], 0);
    let cli = home.cli("sma-cross", "AAPL", &[]).unwrap();
    assert_eq!(cli["tested_before"]["settings"], 1);
    let both = json!({ "symbol": "AAPL", "compare_with": "rsi-reversion" });
    let both = server.backtest("breakout", both).unwrap();
    // `breakout` with another size is another try.
    assert_eq!(both["tested_before"]["settings"], 2);
    assert_eq!(both["tested_before"]["tries"], 4);

    let list = home.command().args(["--json", "tested"]).output().unwrap();
    let list: Value = serde_json::from_slice(&list.stdout).unwrap();
    let tests = list["tests"].as_array().unwrap();
    let by: Vec<&str> = tests.iter().map(|t| t["by"].as_str().unwrap()).collect();
    assert_eq!(by, ["mcp", "mcp", "cli", "mcp"]);
    // The command gives what the AI app got.
    let command = tests[3]["command"].as_str().unwrap();
    assert!(command.contains("--max-volume 5% --size 3"), "{command}");
    let words = command.split(' ').skip(1);
    let again = home.command().arg("--json").args(words).output().unwrap();
    let again: Value = serde_json::from_slice(&again.stdout).unwrap();
    assert_eq!(again["result"]["fills"], tool["fills"]);
    assert_eq!(again["result"]["final_equity"], tool["final_equity"]);
}

/// A rule from the chat has no file, so no command can repeat it. As a file with the same settings it is no other try.
#[test]
fn a_rule_from_the_chat_is_in_the_list_without_a_command() {
    let home = Home::new("log-chat");
    let mut server = Server::start(&home);
    let text = "name = 'my rule'\nkind = 'rules'\nsize = '20%'\nentry = ['close > sma(20)']\n\
                exit = ['close < sma(20)']\n";
    let tool = server.backtest(text, json!({ "symbol": "AAPL" })).unwrap();
    assert_eq!(tool["tested_before"]["settings"], 0);
    let path = home.0.join("mine.toml");
    std::fs::write(&path, text).unwrap();
    let cli = home.cli(path.to_str().unwrap(), "AAPL", &[]).unwrap();
    assert_eq!(cli["tested_before"]["settings"], 0);

    let list = home.command().args(["--json", "tested"]).output().unwrap();
    let list: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(list["different_settings"], 1, "{list:#}");
    let [file, chat] = [0, 1].map(|n| &list["tests"][n]);
    assert!(
        chat["command"].is_null() && file["command"].is_string(),
        "{list:#}"
    );
    assert!(
        chat["settings"].as_str().unwrap().contains("sma(20)"),
        "{chat:#}"
    );
    let shown = home.command().arg("tested").output().unwrap();
    let shown = String::from_utf8(shown.stdout).unwrap();
    let words = shown.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        words.contains("no command, because the rule was only in a chat"),
        "{shown}"
    );
}
