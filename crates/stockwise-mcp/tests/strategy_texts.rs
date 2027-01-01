//! A strategy given as text is tested like the same one in a file, is explained in plain words, and can
//! neither be saved nor name a file.

mod common;

use common::{TempDir, call, offline};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use stockwise_mcp::{McpContext, StockWiseMcpServer};
use stockwise_types::{Bar, InstrumentId, Price};
use stockwise_vault::{SegmentKind, Vault};

const DAY: i64 = 86_400 * 1_000_000_000;
/// 2 January 2023, 14:30 UTC.
const FIRST: i64 = 1_672_669_800 * 1_000_000_000;

const DIP: &str = r#"# Buys a dip in a rising share.
name = "dip"
kind = "rules"
size = "20%"
entry = ["rsi(3) < 40", { any_of = ["close > sma(20)", "close  >  50"] }]
exit = ["rsi(3) > 60"]
trailing_stop_pct = "8"
exit_after_bars = 15"#;
const BASKET: &str = "name = \"basket\"\nkind = \"rebalance\"\nevery = \"month\"\n";

/// Everything that is counted from the price paid, in shares or in weeks.
const WEEKS: &str = r#"name = "weeks"
kind = "rules"
order_qty = "1"
entry = ["close > sma(3)", "close on 1w > low[1] on 1w"]
exit = ["close < sma(3) on 1w"]
stop_loss_pct = "5"
take_profit_pct = "9"
wait_after_exit = 2
max_positions = 2
rank_by = "return(2) on 1w""#;

/// [`DIP`] turned around.
fn short() -> String {
    let side = "side = \"short\"\nborrow_rate = \"3%\"";
    DIP.replace("exit_after_bars = 15", side)
}

/// 300 days of five shares that go up and down, each in its own rhythm.
fn with_prices(dir: &TempDir) -> McpContext {
    let ctx = offline(dir);
    let vault = Vault::open(&ctx.vault_dir).unwrap();
    for (n, symbol) in (3_i64..).zip(["AAPL", "MSFT", "JNJ", "JPM", "KO"]) {
        let id: InstrumentId = symbol.parse().unwrap();
        let bars: Vec<Bar> = (0..300)
            .map(|day| {
                let close = 100 + day / 10 + (day % (4 * n) - 2 * n).abs();
                let price = |v: i64| Price::try_new(Decimal::from(v)).unwrap();
                Bar {
                    instrument: id.clone(),
                    open_ts_ns: FIRST + day * DAY,
                    close_ts_ns: FIRST + day * DAY + DAY / 4,
                    open: price(close - 1),
                    high: price(close + 2),
                    low: price(close - 2),
                    close: price(close),
                    volume: dec!(1000000),
                }
            })
            .collect();
        vault.write_bars(&id, SegmentKind::Bars1d, &bars).unwrap();
    }
    ctx
}

fn file(dir: &TempDir, name: &str, text: &str) -> String {
    let path = dir.0.join(name);
    std::fs::write(&path, text).unwrap();
    path.to_str().unwrap().to_string()
}

fn files(dir: &TempDir) -> Vec<String> {
    let entries = std::fs::read_dir(&dir.0).unwrap();
    let mut names: Vec<String> = entries
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn a_text_gives_the_result_of_the_same_file() {
    let dir = TempDir::new();
    let server = StockWiseMcpServer::new(with_prices(&dir));
    let short = short();
    for (text, symbols, extra) in [
        (
            short.as_str(),
            json!({ "symbols": "AAPL,MSFT" }),
            json!({ "walkforward": true, "compare_with": "breakout" }),
        ),
        (&short, json!({ "symbol": "AAPL" }), json!({})),
        (
            DIP,
            json!({ "symbol": "AAPL" }),
            json!({ "walkforward": true }),
        ),
        (
            DIP,
            json!({ "symbols": "AAPL,MSFT,JNJ" }),
            json!({ "size": "10%" }),
        ),
        (
            WEEKS,
            json!({ "symbols": "AAPL,MSFT,JNJ,JPM" }),
            json!({ "walkforward": true }),
        ),
        (
            BASKET,
            json!({ "symbols": "AAPL,MSFT,JNJ,JPM,KO" }),
            json!({}),
        ),
    ] {
        let path = file(&dir, "same.toml", text);
        let before = files(&dir);
        let run = async |strategy: &str| {
            let mut args = json!({ "strategy": strategy });
            for more in [&symbols, &extra] {
                args.as_object_mut()
                    .unwrap()
                    .extend(more.as_object().unwrap().clone());
            }
            call(&server, "run_backtest", args).await.unwrap()
        };
        let by_file = run(&path).await;
        let mut by_text = run(text).await;
        // A comparison has one report for each strategy.
        let first = |answer: &Value| match answer.get("strategies") {
            Some(all) => all[0].clone(),
            None => answer.clone(),
        };
        assert!(
            first(&by_file)["fill_count"].as_u64().unwrap() > 2,
            "{by_file}"
        );
        assert_eq!(first(&by_file)["short"].is_object(), text == short);
        // To save it for `run`.
        assert_eq!(first(&by_text)["strategy_text"], text);
        let one = match by_text.get_mut("strategies") {
            Some(all) => &mut all[0],
            None => &mut by_text,
        };
        one.as_object_mut().unwrap().remove("strategy_text");
        assert_eq!(by_text, by_file);
        assert_eq!(files(&dir), before, "nothing is saved");
    }
}

/// The size of a test counts for a text as for a file, also when the text has none.
#[tokio::test]
async fn a_text_without_a_size_takes_the_one_of_the_test() {
    let dir = TempDir::new();
    let server = StockWiseMcpServer::new(with_prices(&dir));
    let text = DIP.replace("size = \"20%\"\n", "");
    assert_ne!(text, DIP);
    let path = file(&dir, "same.toml", &text);
    let run = async |strategy: &str, others: &str| {
        let args = json!({ "strategy": strategy, "compare_with": others, "symbol": "AAPL", "size": "10%" });
        call(&server, "run_backtest", args).await.unwrap()["strategies"].take()
    };
    let (by_file, by_text) = (run(&path, "breakout").await, run(&text, "breakout").await);
    assert!(by_file[0]["fill_count"].as_u64().unwrap() > 2, "{by_file}");
    assert_eq!(by_text[0]["final_equity"], by_file[0]["final_equity"]);
    let second = run("breakout", &format!("---\n{text}\n---")).await;
    assert_eq!(second[1]["final_equity"], by_file[0]["final_equity"]);
    // Alone it is no whole strategy.
    for (tool, args) in [
        ("check_strategy", json!({ "strategy": text })),
        (
            "run_backtest",
            json!({ "strategy": text, "symbol": "AAPL" }),
        ),
    ] {
        let why = call(&server, tool, args).await.unwrap_err();
        assert!(why.contains("size"), "{tool}: {why}");
    }
}

/// The line of the setting that is wrong, not of a comment or of a longer condition with the same words.
#[tokio::test]
async fn an_error_names_the_line_of_the_setting_and_not_of_a_comment() {
    let dir = TempDir::new();
    let server = StockWiseMcpServer::new(offline(&dir));
    let head = "# exit = ['rsi(3 > 60']\nname = 'a#b' # rsi(3 > 60\nkind = 'rules'\nsize = '20%'\n";
    for (rules, line) in [
        ("entry = ['close > 5']\nexit = ['rsi(3 > 60']", "line 6"),
        (
            "entry = [\n  'close > 5', # close >\n  'close >',\n]\nexit = ['close < 5']",
            "line 7",
        ),
        (
            "exit = ['close >'] # first in the text\nentry = ['close > 5']",
            "line 5",
        ),
    ] {
        let text = format!("{head}{rules}");
        let why = call(&server, "check_strategy", json!({ "strategy": text })).await;
        let why = why.unwrap_err();
        assert!(
            why.contains(&format!("not valid, {line}:")),
            "{rules}: {why}"
        );
    }
}

/// As the command refuses the same file.
#[tokio::test]
async fn a_text_that_sells_short_is_refused_where_a_file_is() {
    let dir = TempDir::new();
    let server = StockWiseMcpServer::new(with_prices(&dir));
    let short = short();
    let free = short.replace("\nborrow_rate = \"3%\"", "");
    let basket = format!("{BASKET}side = \"short\"\nborrow_rate = \"3%\"\n");
    for (text, symbols, says) in [
        (&short, "RELIANCE.NS", "RELIANCE"),
        (&short, "AAPL,500325.BO", "500325"),
        (&free, "AAPL", "borrow_rate"),
        (&basket, "AAPL,MSFT", "cannot sell short"),
    ] {
        let path = file(&dir, "same.toml", text);
        for strategy in [text, &path] {
            for args in [
                json!({ "strategy": strategy, "symbols": symbols }),
                json!({ "strategy": "breakout", "compare_with": strategy, "symbols": symbols }),
            ] {
                let why = call(&server, "run_backtest", args).await.unwrap_err();
                assert!(why.contains(says), "{strategy} {symbols}: {why}");
                assert!(why.contains("invalid_input"), "{why}");
            }
        }
    }
    let said = call(&server, "check_strategy", json!({ "strategy": short })).await;
    let said = said.unwrap()["note"].to_string();
    assert!(said.contains("backtests only") && said.contains("Indian"));
    let paying = DIP.replace("close > sma(20)", "dividend_yield > 0.02");
    assert_ne!(paying, DIP);
    let said = call(&server, "check_strategy", json!({ "strategy": paying }));
    let said = said.await.unwrap();
    let note = said["note"].as_str().unwrap();
    assert!(
        note.contains("`stockwise backtest` in a terminal") && !note.contains("give the same text"),
        "{note}"
    );
    let said = call(&server, "check_strategy", json!({ "strategy": DIP })).await;
    assert!(!said.unwrap()["note"].to_string().contains("short"));
}

#[tokio::test]
async fn texts_names_and_files_are_compared_in_one_call() {
    let dir = TempDir::new();
    let server = StockWiseMcpServer::new(with_prices(&dir));
    let path = file(&dir, "mine.toml", &DIP.replace("\"dip\"", "\"mine\""));
    let run = async |strategy: &str, others: &str| {
        let args = json!({ "strategy": strategy, "compare_with": others, "symbol": "AAPL" });
        let answer = call(&server, "run_backtest", args).await?;
        let all = answer["strategies"].as_array().unwrap().clone();
        let names = all.iter().map(|one| {
            let text = one["strategy_text"].as_str().map(str::len);
            (one["strategy"].as_str().unwrap().to_string(), text)
        });
        Ok::<_, String>(names.collect::<Vec<_>>())
    };
    let other = DIP
        .replace("\"dip\"", "\"deep, dip\"")
        .replace("< 40", "< 30");
    let others = format!("breakout,{path}\n---\n{other}\n---\nrsi-reversion");
    let named = |name: &str, text: Option<&str>| (name.to_string(), text.map(str::len));
    assert_eq!(
        run(DIP, &others).await.unwrap(),
        [
            named("dip", Some(DIP)),
            named("breakout", None),
            named("mine", None),
            named("deep, dip", Some(&other)),
            named("rsi-reversion", None),
        ]
    );
    // One text needs no lines around it, and a list as it always was still works.
    assert_eq!(run("sma-cross", &other).await.unwrap().len(), 2);
    assert_eq!(
        run(&path, "breakout, rsi-reversion").await.unwrap().len(),
        3
    );
    let same = run(DIP, DIP).await.unwrap_err();
    assert!(
        same.contains("two of the strategies are called `dip`"),
        "{same}"
    );
}

#[tokio::test]
async fn an_error_names_the_line_and_what_was_expected() {
    let dir = TempDir::new();
    let server = StockWiseMcpServer::new(offline(&dir));
    for (from, to, line, expected) in [
        ("kind = \"rules\"", "kind = \"rule\"", "line 3", "`rules`"),
        ("size = \"20%\"", "size = 20", "line 4", "expected a string"),
        (
            "size = \"20%\"",
            "sise = \"20%\"",
            "line 4",
            "expected one of",
        ),
        ("exit_after_bars = 15", "exit_after_bars = ", "line 8", ""),
        ("size = \"20%\"", "size = \"120%\"", "line 4", "size"),
        ("rsi(3) > 60", "rsi(3 > 60", "line 6", "expected `,` or `)`"),
        (
            "close > sma(20)",
            "close > sma(5000)",
            "line 5",
            "from 1 to 1000",
        ),
        (
            "trailing_stop_pct = \"8\"",
            "trailing_stop_pct = \"800\"",
            "line 7",
            "between 0 and 100",
        ),
        (
            "trailing_stop_pct = \"8\"",
            "lookback = 8",
            "line 7",
            "write the number in a condition",
        ),
    ] {
        let wrong = DIP.replace(from, to);
        assert_ne!(wrong, DIP);
        let line = &line.to_string();
        let lower = format!("\n\n{wrong}");
        let number: usize = line.trim_start_matches("line ").parse().unwrap();
        let why = call(&server, "check_strategy", json!({ "strategy": lower })).await;
        let why = why.unwrap_err();
        assert!(why.contains(&format!("line {}", number + 2)), "{to}: {why}");
        for (tool, args) in [
            ("check_strategy", json!({ "strategy": wrong })),
            (
                "run_backtest",
                json!({ "strategy": wrong, "symbol": "AAPL" }),
            ),
            (
                "run_backtest",
                json!({ "strategy": "breakout", "compare_with": wrong, "symbol": "AAPL" }),
            ),
        ] {
            let why = call(&server, tool, args).await.unwrap_err();
            assert!(
                why.contains(line) && why.contains(expected),
                "{tool} {to}: {why}"
            );
            assert!(why.contains("invalid_input"), "{why}");
        }
    }
}

#[tokio::test]
async fn a_text_is_limited_in_size_and_reads_no_file() {
    let dir = TempDir::new();
    let server = StockWiseMcpServer::new(offline(&dir));
    let long = format!("{DIP}\n# {}", "x".repeat(16 * 1024));
    let secret = file(&dir, "secret.toml", "API_KEY = \"made-up-words\"\n");
    let before = files(&dir);
    let named = |value: &str| DIP.replace("rsi(3) > 60", value);
    for (text, says) in [
        (long, "at most 16384 bytes"),
        // There is no setting that includes another file. In single quotes, because a path on Windows has backslashes.
        (format!("include = '{secret}'\n{DIP}"), "unknown field"),
        (
            named(&format!("close of {} > 1", secret.replace('\\', "/"))),
            "line 6",
        ),
        (named("close of ../../secret.toml > 1"), "line 6"),
        (named("close of https://example.com/x > 1"), "line 6"),
        (format!("{secret}\n{secret}\n# ="), "line 1"),
    ] {
        for (tool, args) in [
            ("check_strategy", json!({ "strategy": text })),
            (
                "run_backtest",
                json!({ "strategy": text, "symbol": "AAPL" }),
            ),
            (
                "run_backtest",
                json!({ "strategy": "breakout", "compare_with": text, "symbol": "AAPL" }),
            ),
        ] {
            let why = call(&server, tool, args).await.unwrap_err();
            assert!(why.contains(says), "{tool} {text:.90}: {why}");
            assert!(!why.contains("made-up-words"), "{why}");
        }
    }
    // The check takes no path, so that it cannot be asked what a file says.
    for not_a_text in [
        secret.as_str(),
        "breakout",
        "name = \"x\" kind = \"breakout\"",
    ] {
        let args = json!({ "strategy": not_a_text });
        let why = call(&server, "check_strategy", args).await.unwrap_err();
        assert!(why.contains("text of a strategy file"), "{why}");
    }
    assert_eq!(files(&dir), before, "nothing is saved");
}

#[tokio::test]
async fn the_check_says_what_was_understood_and_opens_nothing() {
    let dir = TempDir::new();
    // Any request would fail, and the answer would say so.
    let server = StockWiseMcpServer::new(offline(&dir));
    let check = async |text: &str| -> Value {
        let answer = call(&server, "check_strategy", json!({ "strategy": text })).await;
        answer.unwrap_or_else(|why| panic!("{text}: {why}"))
    };
    let dip = check(DIP).await;
    assert_eq!(dip["valid"], true);
    assert_eq!(dip["name"], "dip");
    assert_eq!(dip["strategy_text"], DIP);
    assert_eq!(
        dip["understood"],
        json!({
            "buys": "when rsi(3) < 40 AND (close > sma(20) OR close > 50), and `exit` does not hold",
            "sells": "when rsi(3) > 60",
            "size": "20% of the account for each buy",
            "stops": [
                "sells when a bar closes more than 8% below the highest close since the buy",
                "sells after 15 bars, counting the one it was bought on",
            ],
        })
    );
    let other = check(&DIP.replace("close > sma(20)", "close of ^NSEI > sma(200) of ^NSEI")).await;
    assert_eq!(other["looks_at"].as_array().unwrap().len(), 1, "{other}");
    let turned = check(&short()).await;
    assert_eq!(
        turned["understood"],
        json!({
            "buys": "back, when rsi(3) > 60",
            "sells": "short, when rsi(3) < 40 AND (close > sma(20) OR close > 50), and `exit` does not hold",
            "size": "20% of the account for each short sale. Borrowing the shares costs 3% a year",
            "stops": ["buys back when a bar closes more than 8% above the lowest close since the short sale"],
        })
    );
    let weeks = check(WEEKS).await;
    // Three weeks, the first one that can lack its beginning, and the day after them, or one more for `[1]`.
    assert_eq!(weeks["bars_before_first_signal"], 21);
    assert_eq!(
        weeks["understood"],
        json!({
            "buys": "when close > sma(3) AND close on 1w > low[1] on 1w, and `exit` does not hold",
            "sells": "when close < sma(3) on 1w",
            "size": "a fixed quantity of 1 for each buy",
            "stops": [
                "sells when a bar closes 5% or more below the average price paid",
                "sells when a bar closes 9% or more above the average price paid",
            ],
            "also": [
                "after a sale it buys nothing of that symbol for the signals of 2 bars",
                "it holds at most 2 symbols at once; when more give a signal on one bar, the highest return(2) on 1w comes first",
                "`on 1w` means the last week that is over: from its first to its last session, a week is not known yet and the rule sees the week before",
            ],
        })
    );
    let turned = "side = \"short\"\nborrow_rate = \"3%\"\nmax_positions = 2";
    let turned = WEEKS
        .replace("max_positions = 2", turned)
        .replace("rank_by = \"return(2) on 1w\"", "");
    let turned = check(&turned).await;
    let stops = turned["understood"]["stops"].to_string();
    assert!(
        stops.contains(
            "buys back when a bar closes 5% or more above the average price it was sold at"
        ),
        "{stops}"
    );
    assert!(
        stops.contains(
            "buys back when a bar closes 9% or more below the average price it was sold at"
        ),
        "{stops}"
    );
    let also = turned["understood"]["also"].to_string();
    assert!(
        also.contains("after it bought back it sells nothing short of that symbol"),
        "{also}"
    );
    assert!(also.contains("the order of the symbols decides"), "{also}");
    let basket = check(BASKET).await;
    let buys = basket["understood"]["buys"].as_str().unwrap();
    assert!(buys.contains("first trading day of each month"), "{basket}");
    // A limit on losses is said with what still happens after it.
    for (text, said) in [
        (
            DIP.to_string(),
            "buys no more once its money is 15% below the highest value at a close, and still sells",
        ),
        (
            self::short(),
            "sells short no more once its money is 15% below the highest value at a close, and still buys back",
        ),
        (
            BASKET.to_string(),
            "does not rebalance any more once its money is 15% below the highest value at a close, and keeps its shares",
        ),
    ] {
        let limited = check(&format!("max_drawdown_pct = \"15\"\n{text}")).await;
        let stops = limited["understood"]["stops"].as_array().unwrap();
        assert_eq!(stops.last().unwrap(), said);
    }
    // Either of them is enough.
    let drift = check(&format!("{BASKET}drift = \"5%\"\n")).await;
    let buys = drift["understood"]["buys"].as_str().unwrap();
    let both = "on the first trading day of each month, or when a holding is more than 5 points";
    assert!(buys.starts_with(both), "{drift}");
    for (text, never) in [
        (DIP.to_string(), "never goes down"),
        (self::short(), "never goes up"),
    ] {
        let atr = text.replace("trailing_stop_pct = \"8\"", "atr_stop_mult = 2.5");
        let stop = check(&atr).await["understood"]["stops"][0].to_string();
        assert!(
            stop.contains("2.5 times atr(14)") && stop.contains(never),
            "{stop}"
        );
    }
    assert_eq!(files(&dir), [] as [String; 0]);

    let examples =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/strategies");
    let mut count = 0;
    for entry in std::fs::read_dir(examples).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "toml") {
            let checked = check(&std::fs::read_to_string(&path).unwrap()).await;
            for part in ["buys", "sells", "size"] {
                let said = checked["understood"][part].as_str().unwrap();
                assert!(!said.is_empty(), "{path:?} {part}");
            }
            count += 1;
        }
    }
    assert!(count > 5);
}

/// The size of the bars is only known with the test.
#[tokio::test]
async fn a_text_that_looks_at_hours_is_valid_and_refused_on_days() {
    let dir = TempDir::new();
    let server = StockWiseMcpServer::new(with_prices(&dir));
    let hours = WEEKS.replace("sma(3) on 1w", "sma(3) on 1h");
    let args = json!({ "strategy": hours });
    let checked = call(&server, "check_strategy", args).await.unwrap();
    assert_eq!(checked["bars_before_first_signal"], Value::Null);
    let args = json!({ "strategy": hours, "symbol": "AAPL" });
    let why = call(&server, "run_backtest", args).await.unwrap_err();
    let part = "`sma(3) on 1h` looks at bars that are not larger than the `1d` bars";
    assert!(why.to_string().contains(part), "{why}");
}
