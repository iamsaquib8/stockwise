//! Offline test for OpenAlgo fallback when Yahoo `.NS` REIT/InvIT quotes are stale.

use rust_decimal_macros::dec;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use stockwise_types::InstrumentId;
use stockwise_venues::{
    BinanceFeed, BrokerQuotes, CoinbaseFeed, KeylessRouter, OpenAlgoCredentials, OpenAlgoVenue,
    Secret, YahooFeed,
    broker_quotes::{STALE_QUOTE_NS, is_stale_quote},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const DAY_NS: i64 = 86_400 * 1_000_000_000;

async fn spawn_json_server(body_fn: impl Fn() -> String + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let body_fn = Arc::new(body_fn);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let body = body_fn();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn openalgo_fallback_triggers_when_yahoo_reit_quote_is_stale() {
    let stale_ts_sec = 1_700_000_000i64; // old quote
    let now_ns = (stale_ts_sec + 10 * 86_400) * 1_000_000_000; // 10 days later

    let yahoo_url = spawn_json_server(move || {
        json!({
            "chart": {
                "result": [{
                    "meta": {
                        "symbol": "EMBASSY.NS",
                        "currency": "INR",
                        "regularMarketPrice": 340.0,
                        "regularMarketTime": stale_ts_sec,
                        "chartPreviousClose": 338.0
                    },
                    "timestamp": [stale_ts_sec],
                    "indicators": { "quote": [{ "open": [339.0], "high": [341.0], "low": [338.0], "close": [340.0], "volume": [1000] }] }
                }],
                "error": null
            }
        })
        .to_string()
    })
    .await;

    let openalgo_hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = openalgo_hits.clone();
    let openalgo_url = spawn_json_server(move || {
        hits_clone.fetch_add(1, Ordering::SeqCst);
        json!({
            "status": "success",
            "data": {
                "ltp": 362.5,
                "prev_close": 360.0,
                "bid": 362.0,
                "ask": 363.0,
                "volume": 5000
            }
        })
        .to_string()
    })
    .await;

    let router = KeylessRouter::from_feeds(
        BinanceFeed::with_base_url("http://127.0.0.1:9").unwrap(),
        CoinbaseFeed::with_base_url("http://127.0.0.1:9").unwrap(),
        YahooFeed::with_base_url(yahoo_url).unwrap(),
    );
    let venue = OpenAlgoVenue::new(OpenAlgoCredentials {
        api_key: Secret::new("test-key"),
        url: openalgo_url,
    })
    .unwrap();
    let broker = BrokerQuotes::new(Ok(venue));
    let embassy: InstrumentId = "EMBASSY.NS".parse().unwrap();

    // When quote is fresh (1 day old), OpenAlgo is NOT called.
    let fresh_now_ns = (stale_ts_sec + 86_400) * 1_000_000_000;
    let fresh = router
        .fetch_quote_with_stale_fallback(&embassy, Some(&broker), fresh_now_ns, STALE_QUOTE_NS)
        .await
        .unwrap();
    assert_eq!(fresh.source, "yahoo");
    assert_eq!(fresh.tick.last.as_decimal(), dec!(340));
    assert_eq!(openalgo_hits.load(Ordering::SeqCst), 0);
    assert!(!is_stale_quote(&fresh.tick, fresh_now_ns, STALE_QUOTE_NS));

    // When quote is stale (10 days old), OpenAlgo fallback triggers cleanly.
    let fell_back = router
        .fetch_quote_with_stale_fallback(&embassy, Some(&broker), now_ns, STALE_QUOTE_NS)
        .await
        .unwrap();
    assert_eq!(fell_back.source, "openalgo");
    assert_eq!(fell_back.tick.last.as_decimal(), dec!(362.5));
    assert!(
        fell_back
            .note
            .as_deref()
            .is_some_and(|n| n.contains("stale")),
        "expected stale note, got {:?}",
        fell_back.note
    );
    assert_eq!(openalgo_hits.load(Ordering::SeqCst), 1);
    assert_eq!(STALE_QUOTE_NS, 3 * DAY_NS);
    assert_eq!(fell_back.prev.map(|p| p.as_decimal()), Some(dec!(360)));

    // When OpenAlgo omits prev_close, stale Yahoo prev_close must NOT be paired with OpenAlgo ltp.
    let openalgo_no_prev = spawn_json_server(move || {
        json!({
            "status": "success",
            "data": {
                "ltp": 365.0,
                "bid": 364.5,
                "ask": 365.5,
                "volume": 4000
            }
        })
        .to_string()
    })
    .await;
    let venue_no_prev = OpenAlgoVenue::new(OpenAlgoCredentials {
        api_key: Secret::new("test-key"),
        url: openalgo_no_prev,
    })
    .unwrap();
    let broker_no_prev = BrokerQuotes::new(Ok(venue_no_prev));
    let no_prev = router
        .fetch_quote_with_stale_fallback(&embassy, Some(&broker_no_prev), now_ns, STALE_QUOTE_NS)
        .await
        .unwrap();
    assert_eq!(no_prev.source, "openalgo");
    assert_eq!(no_prev.tick.last.as_decimal(), dec!(365));
    assert_eq!(no_prev.prev, None);
}
