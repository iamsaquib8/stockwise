//! Prices of certain days, in answers that fit a chat and say when something is left out.

mod common;

use common::{TempDir, call, offline, online, priced};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use stockwise_mcp::{McpContext, StockWiseMcpServer};
use stockwise_types::{Bar, InstrumentId, Price, Qty, SessionState, Tick};
use stockwise_vault::{SegmentKind, Vault};

const SECOND: i64 = 1_000_000_000;
const DAY: i64 = 86_400 * SECOND;
/// Monday, 1 January 2024, 14:30 UTC.
const FIRST: i64 = 1_704_119_400 * SECOND;

fn price(value: i64) -> Price {
    Price::try_new(Decimal::from(value)).unwrap()
}

/// The bar of the day `n` days after [`FIRST`]. It closes at 100 + n.
fn bar(n: i64) -> Bar {
    Bar {
        instrument: "AAPL".parse().unwrap(),
        open_ts_ns: FIRST + n * DAY,
        close_ts_ns: FIRST + n * DAY + 23_400 * SECOND - 1,
        open: price(100 + n),
        high: price(102 + n),
        low: price(98 + n),
        close: price(100 + n),
        volume: dec!(1000),
    }
}

/// `count` days of AAPL, one bar on each day, all of them known to be there.
fn save(ctx: &McpContext, count: i64) {
    let id: InstrumentId = "AAPL".parse().unwrap();
    let vault = Vault::open(&ctx.vault_dir).unwrap();
    let bars: Vec<Bar> = (0..count).map(bar).collect();
    vault.write_bars(&id, SegmentKind::Bars1d, &bars).unwrap();
    let range = (FIRST - DAY, FIRST + count * DAY);
    vault
        .add_coverage(&id, SegmentKind::Bars1d, range.0, range.1)
        .unwrap();
}

async fn ask(server: &StockWiseMcpServer, tool: &str, args: Value) -> Value {
    let answer = call(server, tool, args.clone()).await;
    answer.unwrap_or_else(|why| panic!("{tool} {args}: {why}"))
}

fn days(answer: &Value) -> Vec<&str> {
    let bars = answer["bars"].as_array().unwrap();
    bars.iter()
        .map(|bar| bar["day"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn only_the_days_asked_for_are_returned() {
    let dir = TempDir::new();
    let ctx = offline(&dir);
    save(&ctx, 400);
    let server = StockWiseMcpServer::new(ctx);
    let march = json!({ "symbol": "AAPL", "from": "2024-03-04", "to": "2024-03-06" });
    let bars = ask(&server, "get_bars", march.clone()).await;
    assert_eq!(days(&bars), ["2024-03-04", "2024-03-05", "2024-03-06"]);
    assert_eq!(bars["bars"][0]["close"], "163");
    assert_eq!((&bars["count"], &bars["total"]), (&json!(3), &json!(3)));
    assert!(bars["cut"].is_null() && bars["note"].is_null(), "{bars}");

    let export = ask(&server, "vault_export", march).await;
    assert_eq!(export["record_count"], 3);
    assert_eq!(export["data"][2]["close"], "165");
    assert!(export["cut"].is_null(), "{export}");

    // The newest ones up to a day.
    let until = json!({ "symbol": "AAPL", "to": "2024-03-06", "limit": 2 });
    let bars = ask(&server, "get_bars", until).await;
    assert_eq!(days(&bars), ["2024-03-05", "2024-03-06"]);
    assert!(bars["cut"].as_str().unwrap().contains("`from`"), "{bars}");

    // These sizes are built for a test only.
    for (size, instead) in [("1w", "ask for 1d"), ("30m", "ask for 15m")] {
        for dates in [json!({}), json!({ "from": "2024-03-04" })] {
            let mut args = json!({ "symbol": "AAPL", "resolution": size });
            args.as_object_mut()
                .unwrap()
                .extend(dates.as_object().unwrap().clone());
            let why = call(&server, "get_bars", args).await.unwrap_err();
            assert!(
                why.contains("invalid_input") && why.contains(instead),
                "{why}"
            );
        }
    }

    for wrong in [
        json!({ "symbol": "AAPL", "from": "March 2024" }),
        json!({ "symbol": "AAPL", "from": "2024-03-06", "to": "2024-03-04" }),
        json!({ "symbol": "AAPL", "from": "2024-03-04", "to": "2024-03-06", "skip": 3 }),
        json!({ "symbol": "AAPL", "limit": 5001 }),
    ] {
        for tool in ["get_bars", "vault_export"] {
            let why = call(&server, tool, wrong.clone()).await.unwrap_err();
            assert!(why.contains("invalid_input"), "{tool} {wrong}: {why}");
            assert!(!why.contains("`--from`"), "{why}");
        }
    }
}

#[tokio::test]
async fn a_cut_answer_says_so_and_the_parts_make_up_the_whole() {
    let dir = TempDir::new();
    let ctx = offline(&dir);
    save(&ctx, 1000);
    let server = StockWiseMcpServer::new(ctx);
    for (tool, rows, count) in [
        ("get_bars", "bars", "count"),
        ("vault_export", "data", "record_count"),
    ] {
        let mut args = json!({ "symbol": "AAPL", "from": "2024-01-01" });
        let (mut seen, mut parts) = (Vec::new(), 0);
        loop {
            let answer = ask(&server, tool, args.clone()).await;
            // What Claude Code still shows in the chat.
            assert!(
                answer.to_string().len() < 50_000,
                "{tool}: {}",
                answer.to_string().len()
            );
            assert_eq!(answer["total"], 1000);
            let part = answer[rows].as_array().unwrap();
            assert_eq!(answer[count], part.len());
            seen.extend(part.iter().map(|row| row["open_ts_ns"].as_i64().unwrap()));
            parts += 1;
            let left = 1000 - seen.len();
            let cut = answer["cut"].as_str().unwrap();
            if left == 0 {
                assert!(!cut.contains("left"), "{cut}");
                break;
            }
            assert!(cut.contains(&format!("{left} are left")), "{cut}");
            assert!(cut.contains(&format!("`skip` {}", seen.len())), "{cut}");
            args["skip"] = json!(seen.len());
        }
        assert!(parts > 1);
        assert!(
            seen.iter().copied().eq((0..1000).map(|n| FIRST + n * DAY)),
            "{tool}"
        );
    }
    // All at once, for an app that wants that.
    let all = json!({ "symbol": "AAPL", "from": "2024-01-01", "limit": 5000 });
    let all = ask(&server, "get_bars", all).await;
    assert_eq!(all["count"], 1000);
    assert!(all["cut"].is_null());
    // Without dates it is the newest ones as before, and that is said.
    let newest = ask(&server, "get_bars", json!({ "symbol": "AAPL" })).await;
    assert_eq!(newest["count"], 100);
    assert_eq!(newest["bars"][99]["open_ts_ns"], FIRST + 999 * DAY);
    assert!(newest["cut"].as_str().unwrap().contains("newest 100"));
    let csv = json!({ "symbol": "AAPL", "format": "csv" });
    let csv = ask(&server, "vault_export", csv).await;
    assert_eq!(csv["data"].as_str().unwrap().lines().count(), 201);
    assert!(
        csv["cut"].as_str().unwrap().contains("800 are left"),
        "{csv}"
    );
}

#[tokio::test]
async fn a_long_period_is_summed_up() {
    let dir = TempDir::new();
    let ctx = offline(&dir);
    save(&ctx, 1000);
    let server = StockWiseMcpServer::new(ctx);
    let year =
        json!({ "symbol": "AAPL", "from": "2024-01-01", "to": "2024-12-31", "summary": true });
    let answer = ask(&server, "get_bars", year).await;
    assert!(
        answer["bars"].is_null() && answer["cut"].is_null(),
        "{answer}"
    );
    let wanted = json!({
        "days": 366,
        "first_day": "2024-01-01",
        "last_day": "2024-12-31",
        "first_close": "100",
        "last_close": "465",
        "highest": { "price": "467", "day": "2024-12-31" },
        "lowest": { "price": "98", "day": "2024-01-01" },
    });
    assert_eq!(answer["summary"], wanted);
    for (wrong, says) in [
        (json!({ "symbol": "AAPL", "summary": true }), "`from`"),
        (
            json!({ "symbol": "AAPL", "summary": true, "from": "2024-01-01", "limit": 5 }),
            "leave out",
        ),
    ] {
        let why = call(&server, "get_bars", wrong).await.unwrap_err();
        assert!(why.contains(says), "{why}");
    }
}

/// A venue that has the 30 days from [`FIRST`] on, and counts how often it is asked.
async fn with_venue(dir: &TempDir) -> (McpContext, Arc<AtomicUsize>) {
    let asked = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&asked);
    let ctx = online(dir, move |_| {
        count.fetch_add(1, SeqCst);
        let mut chart = priced(500);
        let at = |f: &dyn Fn(&Bar) -> i64| (0..30).map(|n| f(&bar(n))).collect::<Vec<i64>>();
        let close = at(&|b| (b.open_ts_ns - FIRST) / DAY + 500);
        chart["timestamp"] = json!(at(&|b| b.open_ts_ns / SECOND));
        chart["indicators"]["quote"][0] =
            json!({ "open": close, "high": close, "low": close, "close": close, "volume": close });
        Some(chart)
    })
    .await;
    (ctx, asked)
}

#[tokio::test]
async fn days_that_are_not_all_saved_come_from_the_venue_and_are_not_saved() {
    let dir = TempDir::new();
    let (ctx, asked) = with_venue(&dir).await;
    let vault_dir = ctx.vault_dir.clone();
    save(&ctx, 10);
    let server = StockWiseMcpServer::new(ctx);
    let first = json!({ "symbol": "AAPL", "from": "2024-01-02", "to": "2024-01-04" });
    let saved = ask(&server, "get_bars", first).await;
    assert_eq!(saved["source"], "vault");
    assert_eq!(asked.load(SeqCst), 0, "saved days need no request");

    let more = json!({ "symbol": "AAPL", "from": "2024-01-08", "to": "2024-01-12" });
    let live = ask(&server, "get_bars", more.clone()).await;
    assert_eq!(live["source"], "live");
    assert_eq!(live["total"], 5);
    assert_eq!(live["bars"][0]["close"], "507");
    let saved = ask(&server, "vault_export", more.clone()).await;
    assert_eq!(saved["total"], 3, "a tool that only reads saves nothing");

    // Without a connection the saved ones come with a warning.
    let server = StockWiseMcpServer::new(McpContext {
        vault_dir,
        ..offline(&dir)
    });
    let old = ask(&server, "get_bars", more).await;
    assert_eq!(old["total"], 3);
    assert!(
        old["note"].as_str().unwrap().contains("can be missing"),
        "{old}"
    );
    // Saved minutes of a period that no venue is asked for.
    let year =
        json!({ "symbol": "AAPL", "resolution": "1m", "from": "2024-01-01", "to": "2024-12-31" });
    let why = call(&server, "get_bars", year.clone()).await.unwrap_err();
    assert!(why.contains("too many 1m bars"), "{why}");
    let id: InstrumentId = "AAPL".parse().unwrap();
    let vault = Vault::open(&dir.0.join("vault")).unwrap();
    vault
        .write_bars(&id, SegmentKind::Bars1m, &[bar(3), bar(4)])
        .unwrap();
    drop(vault);
    let minutes = ask(&server, "get_bars", year).await;
    assert_eq!(
        (&minutes["total"], &minutes["source"]),
        (&json!(2), &json!("vault"))
    );
    let note = minutes["note"].as_str().unwrap();
    assert!(
        note.contains("can be missing") && note.contains("too long"),
        "{note}"
    );
    let none = json!({ "symbol": "AAPL", "from": "2025-01-01", "to": "2025-01-31" });
    let why = call(&server, "get_bars", none).await.unwrap_err();
    assert!(
        why.contains("on these days") && why.contains("network"),
        "{why}"
    );
}

#[tokio::test]
async fn a_weekend_has_no_prices_and_the_answer_says_why() {
    let dir = TempDir::new();
    let ctx = offline(&dir);
    save(&ctx, 2);
    let vault = Vault::open(&ctx.vault_dir).unwrap();
    let id: InstrumentId = "AAPL".parse().unwrap();
    vault
        .add_coverage(&id, SegmentKind::Bars1d, FIRST, FIRST + 30 * DAY)
        .unwrap();
    drop(vault);
    let server = StockWiseMcpServer::new(ctx);
    for summary in [false, true] {
        let weekend = json!({ "symbol": "AAPL", "from": "2024-01-06", "to": "2024-01-07", "summary": summary });
        let answer = ask(&server, "get_bars", weekend).await;
        assert_eq!(answer["total"], 0);
        assert!(
            answer["note"].as_str().unwrap().contains("closed"),
            "{answer}"
        );
    }
}

#[tokio::test]
async fn prices_that_begin_later_or_end_earlier_are_named() {
    let dir = TempDir::new();
    let (ctx, asked) = with_venue(&dir).await;
    let server = StockWiseMcpServer::new(ctx);
    let wide =
        json!({ "symbol": "AAPL", "from": "2023-01-01", "to": "2024-12-31", "summary": true });
    let wide = ask(&server, "get_bars", wide).await;
    let note = wide["note"].as_str().unwrap();
    assert!(note.contains("begin on 2024-01-01"), "{note}");
    assert!(note.contains("end on 2024-01-30"), "{note}");
    let near = json!({ "symbol": "AAPL", "from": "2023-12-29", "to": "2024-02-01" });
    let near = ask(&server, "get_bars", near).await;
    assert!(near["note"].is_null(), "a holiday is no gap: {near}");

    // Years of minutes would be thousands of requests.
    asked.store(0, SeqCst);
    let minutes = json!({ "symbol": "BTCUSDT", "resolution": "1m", "from": "2020-01-01" });
    let why = call(&server, "get_bars", minutes).await.unwrap_err();
    assert!(why.contains("shorter period"), "{why}");
    assert_eq!(asked.load(SeqCst), 0);
}

#[tokio::test]
async fn arguments_that_ask_for_nothing_change_nothing() {
    let dir = TempDir::new();
    let ctx = offline(&dir);
    save(&ctx, 150);
    let server = StockWiseMcpServer::new(ctx);
    let usual = ask(&server, "get_bars", json!({ "symbol": "AAPL" })).await;
    let filled = json!({ "symbol": "AAPL", "summary": false, "skip": 0 });
    assert_eq!(
        ask(&server, "get_bars", filled).await["bars"],
        usual["bars"]
    );
}

#[tokio::test]
async fn recorded_prices_are_exported_by_day_and_in_parts() {
    let dir = TempDir::new();
    let ctx = offline(&dir);
    let id: InstrumentId = "AAPL".parse().unwrap();
    let ticks: Vec<Tick> = (0..600)
        .map(|n| Tick {
            instrument: id.clone(),
            ts_ns: FIRST + n / 300 * DAY + n % 300 * SECOND,
            last: price(100 + n),
            size: Qty::new(dec!(1)),
            bid: None,
            ask: None,
            session: SessionState::Regular,
        })
        .collect();
    let vault = Vault::open(&ctx.vault_dir).unwrap();
    vault.write_ticks(&id, &ticks).unwrap();
    drop(vault);
    let server = StockWiseMcpServer::new(ctx);
    let second =
        json!({ "symbol": "AAPL", "kind": "ticks", "from": "2024-01-02", "to": "2024-01-02" });
    let answer = ask(&server, "vault_export", second).await;
    assert_eq!(
        (&answer["record_count"], &answer["total"]),
        (&json!(200), &json!(300))
    );
    assert_eq!(answer["data"][0]["last"], "400");
    assert!(
        answer["cut"].as_str().unwrap().contains("100 are left"),
        "{answer}"
    );
}
