//! Previous close / 24-hour open parsing, offline against a local HTTP stub.

use rust_decimal_macros::dec;
use stockwise_types::InstrumentId;
use stockwise_venues::{BinanceFeed, CoinbaseFeed, KeylessRouter, MarketFeed, YahooFeed};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Answer every request with the body of the first route its path contains.
async fn stub(routes: &'static [(&'static str, &'static str)]) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0_u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let path = request.split_whitespace().nth(1).unwrap_or("");
                let (status, body) = routes.iter().find(|(part, _)| path.contains(part)).map_or(
                    (
                        "404 Not Found",
                        r#"{"chart":{"result":null,"error":{"code":"Not Found"}}}"#,
                    ),
                    |(_, b)| ("200 OK", *b),
                );
                let reply = format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
            });
        }
    });
    url
}

const ROUTES: &[(&str, &str)] = &[
    (
        "/v8/finance/chart/AAPL",
        r#"{"chart":{"result":[{"meta":{"regularMarketPrice":110,"chartPreviousClose":100}}]}}"#,
    ),
    (
        "/v8/finance/chart/NEW",
        r#"{"chart":{"result":[{"meta":{"regularMarketPrice":110}}]}}"#,
    ),
    (
        "/api/v3/ticker/24hr",
        r#"{"openPrice":"90","prevClosePrice":"1","bidPrice":"99","bidQty":"1","askPrice":"101","askQty":"1"}"#,
    ),
    (
        "/products/BTC-USD/ticker",
        r#"{"bid":"99","ask":"101","price":"100","size":"1"}"#,
    ),
    ("/products/BTC-USD/stats", r#"{"open":"80","last":"100"}"#),
    (
        "/products/ETH-USD/ticker",
        r#"{"bid":"99","ask":"101","price":"100","size":"1"}"#,
    ),
];

#[tokio::test]
async fn router_forwards_each_venue_previous_price() {
    let url = stub(ROUTES).await;
    let router = KeylessRouter::from_feeds(
        BinanceFeed::with_base_url(&url).unwrap(),
        CoinbaseFeed::with_base_url(&url).unwrap(),
        YahooFeed::with_base_url(&url).unwrap(),
    );
    for (symbol, last, prev) in [
        ("AAPL", dec!(110), Some(dec!(100))),
        ("NEW", dec!(110), None),
        ("BTCUSDT", dec!(100), Some(dec!(90))),
        ("BTC-USD", dec!(100), Some(dec!(80))),
        // Stats unavailable: the quote still arrives.
        ("ETH-USD", dec!(100), None),
    ] {
        let id: InstrumentId = symbol.parse().unwrap();
        let (tick, got) = router.fetch_quote_with_prev_close(&id).await.unwrap();
        assert_eq!(tick.last.as_decimal(), last, "{symbol}");
        assert_eq!(got.map(|p| p.as_decimal()), prev, "{symbol}");
    }
}
