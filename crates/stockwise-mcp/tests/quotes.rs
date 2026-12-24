//! A price comes with its currency and its age.

mod common;

use common::{TempDir, call, online, priced};
use serde_json::{Value, json};
use std::time::{SystemTime, UNIX_EPOCH};
use stockwise_mcp::StockWiseMcpServer;

const DAY: i64 = 86_400;

fn now() -> i64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    i64::try_from(now.as_secs()).unwrap()
}

/// Last traded `ago` seconds ago, in a session from `start` to `end` seconds from now.
fn chart(currency: &str, ago: i64, start: i64, end: i64) -> Value {
    let mut chart = priced(126);
    chart["meta"]["currency"] = json!(currency);
    chart["meta"]["regularMarketTime"] = json!(now() - ago);
    chart["meta"]["currentTradingPeriod"] =
        json!({ "regular": { "start": now() + start, "end": now() + end } });
    chart
}

#[tokio::test]
async fn a_quote_says_its_currency_time_age_and_whether_the_market_is_open() {
    let dir = TempDir::new();
    let ctx = online(&dir, |path| {
        let hour = 3_600;
        Some(if path.contains("VOD.L") {
            chart("GBp", 60, -hour, hour)
        } else if path.contains("VWRL.L") {
            chart("GBP", 60, -hour, hour)
        } else if path.contains("RELIANCE") {
            // The clock says open, but nothing has traded since the session before.
            chart("INR", DAY, -hour, hour)
        } else if path.contains("MSFT") {
            priced(126)
        } else {
            chart("USD", 10 * hour, 5 * hour, 11 * hour)
        })
    })
    .await;
    let server = StockWiseMcpServer::new(ctx);
    let quote = async |symbol: &str| {
        let quote = call(&server, "get_quote", json!({ "symbol": symbol })).await;
        quote.unwrap()
    };

    let pence = quote("VOD.L").await;
    assert_eq!(pence["currency"], "GBP", "{pence}");
    assert_eq!(pence["last"], "1.26", "{pence}");
    let note = pence["currency_note"].as_str().unwrap();
    assert!(
        note.contains("pence") && note.contains("already in GBP"),
        "{note}"
    );
    assert_eq!(pence["market_open"], true, "{pence}");
    assert_eq!(pence["session"], "Regular", "{pence}");
    let age = pence["age_seconds"].as_i64().unwrap();
    assert!((60..120).contains(&age), "{pence}");
    let time = pence["price_time"].as_str().unwrap();
    assert!(
        time.len() == 20 && time.starts_with("20") && time.ends_with('Z'),
        "{time}"
    );
    let pounds = quote("VWRL.L").await;
    assert_eq!(pounds["currency"], "GBP");
    assert_eq!(pounds["last"], "126");
    assert_eq!(pounds["currency_note"], Value::Null);

    let closed = quote("AAPL").await;
    assert_eq!(closed["currency"], "USD", "{closed}");
    assert_eq!(closed["market_open"], false, "{closed}");
    assert_eq!(closed["session"], "Closed", "{closed}");
    assert!(
        closed["age_seconds"].as_i64().unwrap() >= 36_000,
        "{closed}"
    );

    let holiday = quote("RELIANCE.NS").await;
    assert_eq!(holiday["market_open"], Value::Null, "{holiday}");
    assert!(holiday["market_note"].as_str().unwrap().contains("holiday"));

    // Without the venue's word the symbol still tells the currency.
    let bare = quote("MSFT").await;
    assert_eq!(bare["currency"], "USD", "{bare}");
    assert_eq!(bare["market_open"], Value::Null, "{bare}");
}
