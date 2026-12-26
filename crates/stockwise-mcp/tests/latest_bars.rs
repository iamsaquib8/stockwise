//! Old saved bars are not passed off as the latest.

mod common;

use common::{TempDir, call, offline, online, priced};
use rust_decimal_macros::dec;
use serde_json::json;
use std::time::{SystemTime, UNIX_EPOCH};
use stockwise_mcp::{McpContext, StockWiseMcpServer};
use stockwise_types::{Bar, InstrumentId, Price};
use stockwise_vault::{SegmentKind, Vault};

const DAY: i64 = 86_400;

fn now() -> i64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    i64::try_from(now.as_secs()).unwrap()
}

/// A daily bar that opened `ago` seconds before now and closed at 100.
fn save_bar(ctx: &McpContext, symbol: &str, ago: i64) {
    const SECOND: i64 = 1_000_000_000;
    let id: InstrumentId = symbol.parse().unwrap();
    let px = Price::try_new(dec!(100)).unwrap();
    let open_ts_ns = (now() - ago) * SECOND;
    let bar = Bar {
        instrument: id.clone(),
        open_ts_ns,
        close_ts_ns: open_ts_ns + 23_400 * SECOND - 1,
        open: px,
        high: px,
        low: px,
        close: px,
        volume: dec!(1),
    };
    let vault = Vault::open(&ctx.vault_dir).unwrap();
    vault.write_bars(&id, SegmentKind::Bars1d, &[bar]).unwrap();
}

#[tokio::test]
async fn saved_bars_are_the_latest_only_while_nothing_newer_has_finished() {
    let dir = TempDir::new();
    let ctx = online(&dir, |path| {
        let mut chart = priced(126);
        let days = if path.contains("TSLA") { 10 } else { 1 };
        chart["timestamp"] = json!([now() - days * DAY]);
        chart["indicators"]["quote"][0] =
            json!({ "open": [126], "high": [126], "low": [126], "close": [126], "volume": [1] });
        (path.contains("AAPL") || path.contains("TSLA")).then_some(chart)
    })
    .await;
    save_bar(&ctx, "AAPL", 700 * DAY);
    // Opened moments ago, so the next session cannot have ended yet on any day of the week.
    save_bar(&ctx, "NVDA", 60);
    save_bar(&ctx, "MSFT", 700 * DAY);
    let server = StockWiseMcpServer::new(ctx);
    let bars = async |symbol: &str| {
        let bars = call(&server, "get_bars", json!({ "symbol": symbol })).await;
        bars.unwrap()
    };

    let asked = bars("AAPL").await;
    assert_eq!(asked["source"], "live", "{asked}");
    assert_eq!(asked["bars"][0]["close"], "126", "{asked}");
    assert!(asked["note"].is_null(), "{asked}");
    assert!(asked["last_day"].is_string(), "{asked}");

    let late = bars("TSLA").await;
    assert_eq!(late["source"], "live", "{late}");
    assert!(
        late["note"].as_str().unwrap().contains("no closing price"),
        "{late}"
    );

    let saved = bars("NVDA").await;
    assert_eq!(saved["source"], "vault", "{saved}");
    assert!(saved["note"].is_null(), "{saved}");

    // The venue does not know this one, so the old bars come with their age.
    let old = bars("MSFT").await;
    assert_eq!(old["source"], "vault", "{old}");
    let note = old["note"].as_str().unwrap();
    assert!(
        note.contains("699 days old") && note.contains("404"),
        "{note}"
    );

    let ctx = offline(&dir);
    let old = call(
        &StockWiseMcpServer::new(ctx),
        "get_bars",
        json!({ "symbol": "AAPL" }),
    )
    .await;
    let old = old.unwrap();
    assert!(
        old["note"].as_str().unwrap().contains("699 days old"),
        "{old}"
    );
}

#[tokio::test]
async fn a_day_that_is_left_out_is_named_in_the_note() {
    let dir = TempDir::new();
    let first = 1_714_460_400;
    let ctx = online(&dir, move |_| {
        let mut chart = priced(126);
        chart["timestamp"] = json!([first, first + DAY]);
        chart["indicators"]["quote"][0] = json!({
            "open": [126, 130], "high": [126, 126], "low": [125, 125], "close": [126, 126], "volume": [1, 1]
        });
        Some(chart)
    })
    .await;
    let server = StockWiseMcpServer::new(ctx);
    let bars = call(&server, "get_bars", json!({ "symbol": "AAPL" })).await;
    let bars = bars.unwrap();
    assert_eq!(bars["count"], 1, "{bars}");
    let note = bars["note"].as_str().unwrap();
    assert!(
        note.contains("left out") && note.contains("2024-05-01"),
        "{note}"
    );
}
