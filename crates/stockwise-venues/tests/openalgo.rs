//! The OpenAlgo adapter against made-up answers served on this computer. The field names follow
//! OpenAlgo's public API documentation (<https://docs.openalgo.in>); every value, symbol, id and
//! text is invented here. No real server or broker is involved.

use rust_decimal_macros::dec;
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use stockwise_types::{
    Currency, InstrumentId, Money, OrderIntent, OrderType, Qty, Side, TimeInForce,
};
use stockwise_venues::{
    BinanceFeed, BrokerQuotes, CoinbaseFeed, ExecutionVenue, KeylessRouter, MarketFeed,
    OpenAlgoCredentials, OpenAlgoOrderStatus, OpenAlgoVenue, Secret, VenueError, YahooFeed,
    openalgo_server_url,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const KEY: &str = "test-key-123";

/// What the server does with the next request for a path.
#[derive(Clone)]
enum Reply {
    Json(u16, Value),
    JsonWithRetryAfter(u16, &'static str, Value),
    Text(u16, &'static str),
}

fn ok(body: Value) -> Reply {
    Reply::Json(200, body)
}

#[derive(Default)]
struct Script {
    replies: BTreeMap<&'static str, VecDeque<Reply>>,
    seen: Vec<(String, Value)>,
}

#[derive(Clone, Default)]
struct Server(Arc<Mutex<Script>>);

impl Server {
    /// Queue answers for `/api/v1/{path}`; the last one is given again and again.
    fn on(&self, path: &'static str, reply: Reply) -> &Self {
        let mut script = self.0.lock().unwrap();
        script.replies.entry(path).or_default().push_back(reply);
        self
    }

    fn sent(&self, path: &str) -> Vec<Value> {
        let script = self.0.lock().unwrap();
        let wanted = script.seen.iter().filter(|(p, _)| p == path);
        wanted.map(|(_, body)| body.clone()).collect()
    }

    async fn start(&self) -> OpenAlgoVenue {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let script = self.0.clone();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let script = script.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let (path, body) = loop {
                        let mut chunk = [0; 4096];
                        let n = socket.read(&mut chunk).await.unwrap();
                        assert!(n > 0, "the request ended early");
                        raw.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&raw);
                        let Some((head, body)) = text.split_once("\r\n\r\n") else {
                            continue;
                        };
                        let length: usize = head
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")?
                                    .trim()
                                    .parse()
                                    .ok()
                            })
                            .unwrap();
                        if body.len() >= length {
                            let path = head.split_whitespace().nth(1).unwrap();
                            let path = path.strip_prefix("/api/v1/").unwrap().to_string();
                            break (path, serde_json::from_str::<Value>(body).unwrap());
                        }
                    };
                    let reply = {
                        let mut script = script.lock().unwrap();
                        script.seen.push((path.clone(), body));
                        let queue = script.replies.get_mut(path.as_str()).expect("no answer");
                        if queue.len() > 1 {
                            queue.pop_front().unwrap()
                        } else {
                            queue[0].clone()
                        }
                    };
                    let (status, extra_header, body) = match reply {
                        Reply::Json(status, body) => (status, String::new(), body.to_string()),
                        Reply::JsonWithRetryAfter(status, secs, body) => {
                            (status, format!("Retry-After: {secs}\r\n"), body.to_string())
                        }
                        Reply::Text(status, body) => (status, String::new(), body.to_string()),
                    };
                    let answer = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n{extra_header}\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    socket.write_all(answer.as_bytes()).await.unwrap();
                });
            }
        });
        venue(&url)
    }
}

fn venue(url: &str) -> OpenAlgoVenue {
    OpenAlgoVenue::new(OpenAlgoCredentials {
        api_key: Secret::new(KEY),
        url: url.to_string(),
    })
    .unwrap()
}

fn id(raw: &str) -> InstrumentId {
    raw.parse().unwrap()
}

fn position_row(symbol: &str, exchange: &str, product: &str, qty: &str, average: &str) -> Value {
    json!({
        "symbol": symbol, "exchange": exchange, "product": product,
        "quantity": qty, "average_price": average
    })
}

fn position_book(rows: &[Value]) -> Reply {
    ok(json!({ "status": "success", "data": rows }))
}

#[tokio::test]
async fn reads_every_answer() {
    let holding = |symbol: &str, quantity: u32| json!({"symbol": symbol, "exchange": "NSE", "product": "CNC", "quantity": quantity});
    let order = |id: &str, pricetype: &str, price: &str, status: &str| {
        json!({"action": "BUY", "symbol": "ACME", "exchange": "NSE", "orderid": id,
            "product": "MIS", "quantity": "2", "price": price, "pricetype": pricetype,
            "order_status": status, "trigger_price": "0"})
    };
    let server = Server::default();
    server
        .on(
            "ping",
            ok(json!({"status": "success", "data": {"broker": "demobroker"}})),
        )
        .on(
            "analyzer",
            ok(json!({"status": "success", "data": {"analyze_mode": false}})),
        )
        .on(
            "funds",
            ok(json!({"status": "success", "data": {"availablecash": "4812.40"}})),
        )
        .on(
            "holdings",
            ok(json!({"status": "success", "data": {
                "holdings": [holding("ACME", 3), holding("ZEBRA", 8)]
            }})),
        )
        .on(
            "orderbook",
            ok(json!({"status": "success", "data": {"orders": [
                order("TEST-1", "MARKET", "41", "complete"),
                order("TEST-2", "LIMIT", "39.5", "cancelled")
            ]}})),
        )
        .on(
            "quotes",
            ok(json!({"status": "success", "data": {
                "ltp": "41.35", "bid": "41.3", "ask": "41.4", "prev_close": "40.8"
            }})),
        );
    let venue = server.start().await;

    assert_eq!(venue.broker().await.unwrap(), "demobroker");
    assert!(!venue.analyzer_mode().await.unwrap());
    assert_eq!(
        venue.balances().await.unwrap(),
        vec![Money::new(dec!(4812.40), Currency::INR)]
    );
    let holdings = venue.holdings().await.unwrap();
    assert_eq!(holdings.len(), 2);
    assert_eq!(
        (holdings[1].instrument.clone(), holdings[1].qty),
        (id("NSE:ZEBRA"), dec!(8))
    );
    let orders = venue.order_book().await.unwrap();
    assert_eq!(orders[0].status, OpenAlgoOrderStatus::Complete);
    assert_eq!(orders[1].status, OpenAlgoOrderStatus::Cancelled);
    assert_eq!(orders[1].price.unwrap().as_decimal(), dec!(39.5));
    assert_eq!(orders[1].trigger_price, None);
    let (tick, prev_close) = venue.quote(&id("ACME.NS")).await.unwrap();
    assert_eq!(tick.last.as_decimal(), dec!(41.35));
    assert_eq!(tick.bid.unwrap().as_decimal(), dec!(41.3));
    assert_eq!(prev_close.unwrap().as_decimal(), dec!(40.8));

    // Only the fields OpenAlgo documents for each request are sent.
    assert_eq!(server.sent("funds"), [json!({"apikey": KEY})]);
    assert_eq!(
        server.sent("quotes"),
        [json!({"apikey": KEY, "symbol": "ACME", "exchange": "NSE"})]
    );
}

#[tokio::test]
async fn positions_leave_nothing_out_and_make_no_cost_up() {
    let server = Server::default();
    let mixed = [
        position_row("ZEBRA", "NSE", "MIS", "-4", "61.5"),
        position_row("KIWI", "NSE", "MIS", "0", "0.0"),
        position_row("ACME", "NSE", "MIS", "-30", "7.25"),
    ];
    let two_products = [
        position_row("ZEBRA", "NSE", "MIS", "2", "63"),
        position_row("ZEBRA", "NSE", "CNC", "3", "58"),
    ];
    let mut carried = position_row("ZEBRA", "NSE", "MIS", "2", "63");
    carried["average_price_basis"] = json!("some other basis");
    let refused = [
        vec![carried],
        vec![position_row("ZEBRA", "NSE", "MIS", "2", "0.0")],
        vec![position_row("ACME26FEBFUT", "NFO", "NRML", "50", "900")],
        vec![
            position_row("ZEBRA", "NSE", "MIS", "-2", "63"),
            position_row("ZEBRA", "NSE", "CNC", "3", "58"),
        ],
    ];
    server
        .on("positionbook", position_book(&mixed))
        .on("positionbook", position_book(&two_products));
    for rows in &refused {
        server.on("positionbook", position_book(rows));
    }
    let venue = server.start().await;

    let held = venue.positions().await.unwrap();
    let held: Vec<_> = held
        .iter()
        .map(|p| (p.instrument.to_string(), p.net_qty()))
        .collect();
    assert_eq!(
        held,
        [
            ("NSE:ACME".to_string(), dec!(-30)),
            ("NSE:ZEBRA".to_string(), dec!(-4))
        ]
    );
    let held = venue.positions().await.unwrap();
    assert_eq!((held.len(), held[0].net_qty()), (1, dec!(5)));
    for rows in &refused {
        assert!(venue.positions().await.is_err(), "{rows:?}");
    }
}

#[tokio::test]
async fn an_odd_answer_is_an_error_that_never_shows_the_key() {
    let order = |name: &str, value: Value| {
        let mut row = json!({"action": "BUY", "symbol": "ACME", "exchange": "NSE",
            "orderid": "1", "product": "MIS", "quantity": "1", "price": "39.5",
            "trigger_price": "0", "order_status": "open"});
        row[name] = value;
        ok(json!({"status": "success", "data": {"orders": [row]}}))
    };
    let bad = [
        order("symbol", json!("AC ME\u{1b}[2J")),
        order("exchange", json!("NASDAQ")),
        order("orderid", json!("1/../2")),
        order("action", json!("HOLD")),
        order("quantity", json!("0.5")),
        order("quantity", json!("-1")),
        order("price", json!("-39.5")),
        order("price", json!("lots")),
        ok(json!({"status": "success", "data": {"orders": null}})),
        ok(json!({"data": {"orders": []}})),
        Reply::Text(200, "<html>"),
        Reply::Json(500, json!({"status": "success", "data": {"orders": []}})),
    ];
    let server = Server::default();
    for reply in &bad {
        server.on("orderbook", reply.clone());
    }
    server.on(
        "orderbook",
        Reply::Json(
            403,
            json!({"status": "error", "message": format!("bad key {}\u{7}{}", &KEY[..4], &KEY[4..])}),
        ),
    );
    server.on("orderbook", Reply::Text(429, "slow down"));
    server.on("orderbook", order("order_status", json!("half done")));
    // The key where a symbol belongs, whole and split by a control code.
    let split = format!("{}\u{7}{}", &KEY[..4], &KEY[4..]);
    for symbol in ["ZEBRA", KEY, &split] {
        server.on(
            "holdings",
            ok(json!({"status": "success", "data": {"holdings": [
                {"symbol": symbol, "exchange": "NSE", "product": "CNC", "quantity": -5}
            ]}})),
        );
    }
    let venue = server.start().await;
    for _ in 0..3 {
        let error = venue.holdings().await.unwrap_err().to_string();
        assert!(!error.to_ascii_lowercase().contains(KEY), "{error}");
    }

    for n in 0..bad.len() {
        assert!(venue.order_book().await.is_err(), "answer {n}");
    }
    let refused = venue.order_book().await.unwrap_err().to_string();
    assert!(refused.ends_with("HTTP 403: bad key [key]"), "{refused}");
    assert!(matches!(
        venue.order_book().await,
        Err(VenueError::RateLimited { .. })
    ));
    let orders = venue.order_book().await.unwrap();
    assert_eq!(orders[0].status, OpenAlgoOrderStatus::Unknown);
}

#[tokio::test]
async fn it_takes_no_order() {
    let server = Server::default();
    let venue = server.start().await;
    let instrument = id("ACME.NS");
    let intents = [
        OrderIntent::Submit {
            client_order_id: "a".into(),
            instrument: instrument.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(1)),
            order_type: OrderType::Market,
            tif: TimeInForce::Day,
        },
        OrderIntent::Amend {
            client_order_id: "a".into(),
            instrument: instrument.clone(),
            new_qty: Some(Qty::new(dec!(2))),
            new_limit: None,
        },
        OrderIntent::Cancel {
            client_order_id: "a".into(),
            instrument,
        },
    ];
    let mut refusals = vec![venue.cancel("a").await.unwrap_err()];
    for intent in &intents {
        refusals.push(venue.submit(intent).await.unwrap_err());
    }
    for error in refusals {
        assert!(matches!(error, VenueError::Unsupported(_)), "{error}");
        assert!(error.to_string().contains("read only"), "{error}");
    }
    assert!(server.0.lock().unwrap().seen.is_empty());
}

#[test]
fn the_key_is_not_sent_unprotected() {
    for url in [
        "https://openalgo.example.com",
        "https://example.com/openalgo/",
        "http://127.0.0.1:5000",
        "http://localhost:5000/",
        "http://[::1]:5000",
    ] {
        let kept = openalgo_server_url(url).unwrap();
        assert!(!kept.ends_with('/'), "{kept}");
    }
    for url in [
        "http://example.com",
        "http://192.168.1.5:5000",
        "http://127.0.0.1.example.com",
        "http://localhost.example.com",
        "http://localhost@example.com",
        "http://127.0.0.1:5000@example.com",
        "https://user:secret@example.com",
        "https://example.com?apikey=1",
        "https://example.com#a",
        "ftp://127.0.0.1",
        "127.0.0.1:5000",
        "",
    ] {
        assert!(openalgo_server_url(url).is_err(), "{url}");
    }
}

fn five_level_depth() -> Value {
    json!({
        "status": "success",
        "data": {
            "open": 760.0,
            "high": 774.0,
            "low": 758.15,
            "ltp": 769.6,
            "ltq": 205,
            "prev_close": 746.9,
            "volume": 9362799,
            "oi": 161265750,
            "totalbuyqty": 591351,
            "totalsellqty": 835701,
            "asks": [
                {"price": 769.8, "quantity": 430},
                {"price": "769.6", "quantity": "767"},
                {"price": 769.75, "quantity": 1121},
                {"price": 769.65, "quantity": 115},
                {"price": 769.7, "quantity": 162}
            ],
            "bids": [
                {"price": 769.2, "quantity": 399},
                {"price": "769.4", "quantity": "886"},
                {"price": 769.3, "quantity": 351},
                {"price": 769.35, "quantity": 212},
                {"price": 769.25, "quantity": 343}
            ]
        }
    })
}

fn dead_router() -> KeylessRouter {
    let dead = "http://127.0.0.1:1";
    KeylessRouter::from_feeds(
        BinanceFeed::with_base_url(dead).unwrap(),
        CoinbaseFeed::with_base_url(dead).unwrap(),
        YahooFeed::with_base_url(dead).unwrap(),
    )
}

#[tokio::test]
async fn depth_returns_exact_sorted_levels_and_maps_exchanges() {
    let server = Server::default();
    server.on("depth", ok(five_level_depth()));
    let venue = server.start().await;

    let before = chrono::Utc::now().timestamp_nanos_opt().unwrap();
    let nse_book = venue.depth(&id("SBIN.NS"), 10).await.unwrap();
    let after = chrono::Utc::now().timestamp_nanos_opt().unwrap();

    assert_eq!(nse_book.instrument, id("SBIN.NS"));
    assert!(nse_book.ts_ns >= before && nse_book.ts_ns <= after);
    assert_eq!(nse_book.bids.len(), 5);
    assert_eq!(nse_book.asks.len(), 5);
    assert_eq!(nse_book.bids[0].price.as_decimal(), dec!(769.4));
    assert_eq!(nse_book.bids[0].qty.as_decimal(), dec!(886));
    assert_eq!(nse_book.bids[4].price.as_decimal(), dec!(769.2));
    assert_eq!(nse_book.asks[0].price.as_decimal(), dec!(769.6));
    assert_eq!(nse_book.asks[0].qty.as_decimal(), dec!(767));
    assert_eq!(nse_book.asks[4].price.as_decimal(), dec!(769.8));
    assert_eq!(nse_book.spread(), Some(dec!(0.2)));

    // Truncates to requested depth after sorting best levels first.
    let top3 = venue.depth(&id("TCS.BO"), 3).await.unwrap();
    assert_eq!(top3.bids.len(), 3);
    assert_eq!(top3.asks.len(), 3);
    assert_eq!(top3.bids[0].price.as_decimal(), dec!(769.4));
    assert_eq!(top3.asks[0].price.as_decimal(), dec!(769.6));

    // depth == 0 keeps every level returned by the server.
    let all = venue.depth(&id("NSE:INFY"), 0).await.unwrap();
    assert_eq!(all.bids.len(), 5);
    assert_eq!(all.asks.len(), 5);

    assert_eq!(
        server.sent("depth"),
        [
            json!({"apikey": KEY, "symbol": "SBIN", "exchange": "NSE"}),
            json!({"apikey": KEY, "symbol": "TCS", "exchange": "BSE"}),
            json!({"apikey": KEY, "symbol": "INFY", "exchange": "NSE"}),
        ]
    );
}

#[tokio::test]
async fn depth_handles_empty_and_zero_padded_after_hours_books() {
    let server = Server::default();
    server
        .on(
            "depth",
            ok(json!({"status": "success", "data": {"bids": [], "asks": []}})),
        )
        .on(
            "depth",
            ok(json!({
                "status": "success",
                "data": {
                    "bids": [{"price": 0, "quantity": 0}, {"price": 0.0, "quantity": 0}],
                    "asks": [{"price": 0, "quantity": 0}]
                }
            })),
        )
        .on(
            "depth",
            ok(json!({
                "status": "success",
                "data": {
                    "bids": [{"price": 100.5, "quantity": 10}, {"price": 0, "quantity": 0}],
                    "asks": [{"price": 101.0, "quantity": 5}, {"price": 0, "quantity": 0}]
                }
            })),
        );
    let venue = server.start().await;

    let empty = venue.depth(&id("SBIN.NS"), 5).await.unwrap();
    assert!(empty.bids.is_empty());
    assert!(empty.asks.is_empty());
    assert!(empty.ts_ns > 0);

    let padded = venue.depth(&id("SBIN.NS"), 5).await.unwrap();
    assert!(padded.bids.is_empty());
    assert!(padded.asks.is_empty());

    let partial = venue.depth(&id("SBIN.NS"), 5).await.unwrap();
    assert_eq!(partial.bids.len(), 1);
    assert_eq!(partial.asks.len(), 1);
    assert_eq!(partial.best_bid().unwrap().as_decimal(), dec!(100.5));
    assert_eq!(partial.best_ask().unwrap().as_decimal(), dec!(101.0));
}

#[tokio::test]
async fn depth_rejects_malformed_crossed_and_bad_symbol_responses() {
    let level = |px: Value, qty: Value| json!({"price": px, "quantity": qty});
    let book = |bids: Value, asks: Value| {
        ok(json!({"status": "success", "data": {"bids": bids, "asks": asks}}))
    };
    let bad = [
        ok(json!({"status": "success"})),
        ok(json!({"status": "success", "data": null})),
        ok(json!({"status": "success", "data": {"bids": []}})),
        ok(json!({"status": "success", "data": {"asks": []}})),
        ok(json!({"status": "success", "data": {"bids": null, "asks": []}})),
        // Crossed book (best bid > best ask).
        book(
            json!([level(json!(102), json!(1))]),
            json!([level(json!(101), json!(1))]),
        ),
        // Negative price / negative quantity / zero price with positive quantity / fractional share qty.
        book(json!([level(json!(-10), json!(1))]), json!([])),
        book(json!([level(json!(10), json!(-1))]), json!([])),
        book(json!([level(json!(0), json!(5))]), json!([])),
        book(json!([level(json!(10), json!("1.5"))]), json!([])),
        // Missing / non-numeric fields.
        book(json!([{"price": 10}]), json!([])),
        book(json!([level(json!("abc"), json!(1))]), json!([])),
        // Empty body, invalid JSON, HTTP 500.
        Reply::Text(200, ""),
        Reply::Text(200, "<html>not json</html>"),
        Reply::Json(500, json!({"status": "error", "message": "broker down"})),
    ];
    let server = Server::default();
    for reply in &bad {
        server.on("depth", reply.clone());
    }
    server.on(
        "depth",
        Reply::Json(
            403,
            json!({"status": "error", "message": format!("bad key {KEY}")}),
        ),
    );
    server.on(
        "depth",
        Reply::JsonWithRetryAfter(429, "5", json!({"status": "error", "message": "slow down"})),
    );
    server.on(
        "depth",
        Reply::Json(
            429,
            json!({"status": "error", "message": "Rate limit exceeded", "retry_after": 60}),
        ),
    );
    let venue = server.start().await;

    // Non-Indian or ambiguous symbols are rejected before any request is sent.
    for raw in ["AAPL", "SBIN", "NSE:SBIN.BO", "NASDAQ:AAPL"] {
        assert!(venue.depth(&id(raw), 5).await.is_err(), "{raw}");
    }
    assert!(server.sent("depth").is_empty());

    for n in 0..bad.len() {
        assert!(venue.depth(&id("SBIN.NS"), 5).await.is_err(), "answer {n}");
    }

    let auth_err = venue
        .depth(&id("SBIN.NS"), 5)
        .await
        .unwrap_err()
        .to_string();
    assert!(auth_err.contains("HTTP 403"), "{auth_err}");
    assert!(!auth_err.contains(KEY), "{auth_err}");

    let header_rl = venue.depth(&id("SBIN.NS"), 5).await.unwrap_err();
    assert!(
        matches!(
            header_rl,
            VenueError::RateLimited {
                retry_after_ms: Some(5_000),
                ..
            }
        ),
        "{header_rl:?}"
    );
    let body_rl = venue.depth(&id("SBIN.NS"), 5).await.unwrap_err();
    assert!(
        matches!(
            body_rl,
            VenueError::RateLimited {
                retry_after_ms: Some(60_000),
                ..
            }
        ),
        "{body_rl:?}"
    );
}

#[tokio::test]
async fn router_fetch_book_uses_openalgo_without_stale_fallback() {
    // Without a broker connection, NSE/BSE depth remains unsupported (keeping the existing TUI message).
    let no_broker = dead_router();
    assert!(matches!(
        no_broker.fetch_book(&id("SBIN.NS"), 5).await,
        Err(VenueError::Unsupported(_))
    ));

    // With a broker connection, a healthy depth response succeeds and a subsequent failure is returned
    // directly rather than filled with the previous levels.
    let server = Server::default();
    server
        .on("depth", ok(five_level_depth()))
        .on(
            "depth",
            Reply::Json(
                500,
                json!({"status": "error", "message": "upstream failure"}),
            ),
        )
        .on(
            "depth",
            Reply::Json(
                429,
                json!({"status": "error", "message": "too many requests"}),
            ),
        );
    let venue = server.start().await;
    let router = dead_router().with_broker(Arc::new(BrokerQuotes::new(Ok(venue))));

    let first = router.fetch_book(&id("SBIN.NS"), 10).await.unwrap();
    assert_eq!(first.bids.len(), 5);
    assert_eq!(first.asks.len(), 5);
    assert_eq!(first.best_bid().unwrap().as_decimal(), dec!(769.4));

    // HTTP 500 returns an explicit error, never the previous book.
    let failed = router.fetch_book(&id("SBIN.NS"), 10).await.unwrap_err();
    assert!(matches!(failed, VenueError::Rejected { .. }), "{failed:?}");
    assert!(router.broker().unwrap().problem().is_some());

    // HTTP 429 triggers cooldown: next request fails fast without hitting the server.
    let limited = router.fetch_book(&id("SBIN.NS"), 10).await.unwrap_err();
    assert!(
        matches!(limited, VenueError::RateLimited { .. }),
        "{limited:?}"
    );
    let sent_after_limit = server.sent("depth").len();
    let cooling = router.fetch_book(&id("SBIN.NS"), 10).await.unwrap_err();
    assert!(
        matches!(cooling, VenueError::Disconnected(_)),
        "{cooling:?}"
    );
    assert_eq!(server.sent("depth").len(), sent_after_limit);

    // Non-Indian shares and indices never hit OpenAlgo.
    for raw in ["AAPL", "^NSEI"] {
        let err = router.fetch_book(&id(raw), 5).await.unwrap_err();
        assert!(matches!(err, VenueError::Unsupported(_)), "{raw}: {err:?}");
    }
    assert_eq!(server.sent("depth").len(), sent_after_limit);
}
