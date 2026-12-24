//! The OpenAlgo adapter against made-up answers served on this computer. The field names follow
//! OpenAlgo's public API documentation (<https://docs.openalgo.in>); every value, symbol, id and
//! text is invented here. No real server or broker is involved.

use async_trait::async_trait;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use stockwise_engine::{EngineError, LiveBackplane, LiveConfirmation, LiveOrderRouter};
use stockwise_types::{
    Currency, ExecutionEvent, InstrumentId, Money, OrderIntent, OrderType, Position, Price, Qty,
    RiskLimits, Side, TimeInForce,
};
use stockwise_venues::{
    ExecutionVenue, OpenAlgoCredentials, OpenAlgoOrderStatus, OpenAlgoVenue, Secret, VenueError,
    openalgo_server_url,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const KEY: &str = "test-key-123";

/// What the server does with the next request for a path.
#[derive(Clone)]
enum Reply {
    Json(u16, Value),
    Text(u16, &'static str),
    /// Read the request, then close without an answer.
    Hang,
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
                    let (status, body) = match reply {
                        Reply::Json(status, body) => (status, body.to_string()),
                        Reply::Text(status, body) => (status, body.to_string()),
                        Reply::Hang => return,
                    };
                    let answer = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n\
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

fn buy(client_order_id: &str, qty: Decimal, price: Decimal) -> OrderIntent {
    OrderIntent::Submit {
        client_order_id: client_order_id.to_string(),
        instrument: id("ACME.NS"),
        side: Side::Buy,
        qty: Qty::new(qty),
        order_type: OrderType::Limit {
            price: Price::try_new(price).unwrap(),
        },
        tif: TimeInForce::Day,
    }
}

fn placed() -> Reply {
    ok(json!({ "orderid": "TEST-NEW-7", "status": "success" }))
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
    let order = |id: &str, pricetype: &str, price: f64, status: &str| {
        json!({"action": "BUY", "symbol": "ACME", "exchange": "NSE", "orderid": id,
            "product": "MIS", "quantity": "2", "price": price, "pricetype": pricetype,
            "order_status": status, "trigger_price": 0.0})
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
                order("TEST-1", "MARKET", 41.0, "complete"),
                order("TEST-2", "LIMIT", 39.5, "cancelled")
            ]}})),
        )
        .on(
            "quotes",
            ok(json!({"status": "success", "data": {
                "ltp": 41.35, "bid": 41.3, "ask": 41.4, "prev_close": 40.8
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
            "orderid": "1", "product": "MIS", "quantity": "1", "price": 39.5,
            "trigger_price": 0.0, "order_status": "open"});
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
        order("price", json!(-39.5)),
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
            json!({"status": "error", "message": format!("bad key {KEY}\u{7}")}),
        ),
    );
    server.on("orderbook", Reply::Text(429, "slow down"));
    server.on("orderbook", order("order_status", json!("half done")));
    server.on(
        "holdings",
        ok(json!({"status": "success", "data": {"holdings": [
            {"symbol": "ZEBRA", "exchange": "NSE", "product": "CNC", "quantity": -5}
        ]}})),
    );
    let venue = server.start().await;
    assert!(venue.holdings().await.is_err());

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

/// As `src/cli` bridges a venue to the engine.
struct Router(OpenAlgoVenue);

#[async_trait]
impl LiveOrderRouter for Router {
    fn venue_id(&self) -> &str {
        self.0.id()
    }

    async fn submit(&self, intent: &OrderIntent) -> Result<ExecutionEvent, EngineError> {
        self.0
            .submit(intent)
            .await
            .map_err(|e| EngineError::VenueError(e.to_string()))
    }

    async fn cancel(&self, id: &str, _: &InstrumentId) -> Result<ExecutionEvent, EngineError> {
        self.0
            .cancel(id)
            .await
            .map_err(|e| EngineError::VenueError(e.to_string()))
    }

    async fn positions(&self) -> Result<Vec<Position>, EngineError> {
        self.0
            .positions()
            .await
            .map_err(|e| EngineError::VenueError(e.to_string()))
    }

    async fn balances(&self) -> Result<Vec<Money>, EngineError> {
        self.0
            .balances()
            .await
            .map_err(|e| EngineError::VenueError(e.to_string()))
    }
}

async fn send(
    backplane: &mut LiveBackplane<Router>,
    intent: &OrderIntent,
) -> Result<ExecutionEvent, EngineError> {
    let now = chrono::Utc::now().timestamp_nanos_opt().unwrap();
    backplane
        .submit_order(
            intent,
            None,
            Currency::INR,
            Decimal::ONE,
            &BTreeMap::new(),
            now,
        )
        .await
}

#[tokio::test]
async fn the_live_gate_stands_before_every_order() {
    let server = Server::default();
    server
        .on(
            "funds",
            ok(json!({"status": "success", "data": {"availablecash": "90000"}})),
        )
        .on("placeorder", placed())
        .on(
            "cancelorder",
            ok(json!({"orderid": "TEST-NEW-7", "status": "success"})),
        );
    let limits = RiskLimits {
        max_order_notional: dec!(1000),
        max_position_weight_pct: dec!(100),
        max_daily_loss: dec!(1000),
        kill_switch_armed: false,
    };
    let unconfirmed = LiveConfirmation {
        live: true,
        yes_live: false,
    };
    assert!(LiveBackplane::new(Router(server.start().await), unconfirmed, limits).is_err());

    let confirmed = LiveConfirmation {
        live: true,
        yes_live: true,
    };
    let mut backplane =
        LiveBackplane::new(Router(server.start().await), confirmed, limits).unwrap();
    backplane.reconcile_balances().await.unwrap();
    // 100 shares at 40 is over the cap of 1000.
    let too_big = send(&mut backplane, &buy("big", dec!(100), dec!(40))).await;
    assert!(
        matches!(too_big, Err(EngineError::RiskRejected { .. })),
        "{too_big:?}"
    );
    backplane.risk_gate_mut().set_kill_switch(true);
    assert!(
        send(&mut backplane, &buy("killed", dec!(1), dec!(40)))
            .await
            .is_err()
    );
    assert!(server.sent("placeorder").is_empty());

    backplane.risk_gate_mut().set_kill_switch(false);
    let event = send(&mut backplane, &buy("one", dec!(1), dec!(40)))
        .await
        .unwrap();
    assert_eq!(
        event,
        ExecutionEvent::Accepted {
            client_order_id: "one".into(),
            venue_order_id: "TEST-NEW-7".into(),
        }
    );
    assert_eq!(
        server.sent("placeorder"),
        [
            json!({"apikey": KEY, "strategy": "StockWise", "symbol": "ACME", "action": "BUY",
            "exchange": "NSE", "pricetype": "LIMIT", "product": "CNC", "quantity": "1",
            "price": "40"})
        ]
    );
    let again = send(&mut backplane, &buy("one", dec!(1), dec!(40))).await;
    assert!(again.is_err(), "{again:?}");
    assert_eq!(server.sent("placeorder").len(), 1);

    let cancelled = backplane.emergency_cancel_all().await.unwrap();
    assert_eq!(
        cancelled,
        [ExecutionEvent::Cancelled {
            client_order_id: "one".into()
        }]
    );
    assert_eq!(
        server.sent("cancelorder"),
        [json!({"apikey": KEY, "strategy": "StockWise", "orderid": "TEST-NEW-7"})]
    );
}

#[tokio::test]
async fn an_unclear_answer_never_leads_to_a_second_order() {
    let semi_auto = json!({"status": "success", "mode": "semi_auto", "pending_order_id": 7});
    for (reply, says) in [
        (Reply::Hang, "may or may not"),
        (
            Reply::Json(500, json!({"status": "error", "message": "broker"})),
            "may or may not",
        ),
        (
            Reply::Json(502, json!({"status": "error", "message": "lost"})),
            "may or may not",
        ),
        (
            Reply::Json(429, json!({"status": "error", "message": "busy"})),
            "may or may not",
        ),
        (Reply::Text(200, "<html>"), "may or may not"),
        (ok(json!({"status": "success"})), "may or may not"),
        (
            ok(json!({"status": "success", "orderid": "../1"})),
            "may or may not",
        ),
        (
            ok(json!({"status": "success", "orderid": "1", "mode": "paper"})),
            "may or may not",
        ),
        (ok(semi_auto), "waiting for approval"),
    ] {
        let server = Server::default();
        server.on("placeorder", reply).on("placeorder", placed());
        let venue = server.start().await;
        let error = venue
            .submit(&buy("a", dec!(1), dec!(40)))
            .await
            .unwrap_err();
        assert!(error.to_string().contains(says), "{error}");
        for next in ["a", "b"] {
            let error = venue
                .submit(&buy(next, dec!(1), dec!(40)))
                .await
                .unwrap_err();
            assert!(error.to_string().contains("not sent"), "{error}");
        }
        assert_eq!(server.sent("placeorder").len(), 1, "{error}");
    }
}

#[tokio::test]
async fn a_clear_refusal_is_a_rejection_and_the_next_order_goes_out() {
    let refusals = [
        Reply::Json(400, json!({"status": "error", "message": "bad field"})),
        Reply::Json(403, json!({"status": "error", "message": "key refused"})),
        ok(json!({"status": "error", "message": "not enough cash here"})),
        ok(json!({"status": "success", "orderid": "TEST-SIM-1", "mode": "analyze"})),
    ];
    let server = Server::default();
    for reply in &refusals {
        server.on("placeorder", reply.clone());
    }
    server.on("placeorder", placed());
    let venue = server.start().await;
    for n in 0..refusals.len() {
        let event = venue
            .submit(&buy(&format!("r{n}"), dec!(1), dec!(40)))
            .await
            .unwrap();
        assert!(
            matches!(event, ExecutionEvent::Rejected { .. }),
            "{event:?}"
        );
    }
    // Nothing that was refused, a simulated order included, can be cancelled as if it were real.
    assert!(venue.cancel("r3").await.is_err());
    let event = venue.submit(&buy("real", dec!(1), dec!(40))).await.unwrap();
    assert!(
        matches!(event, ExecutionEvent::Accepted { .. }),
        "{event:?}"
    );
}

#[tokio::test]
async fn what_cannot_be_sent_as_asked_is_not_sent() {
    let server = Server::default();
    let venue = server.start().await;
    let mut ioc = buy("i", dec!(1), dec!(40));
    if let OrderIntent::Submit { tif, .. } = &mut ioc {
        *tif = TimeInForce::Ioc;
    }
    let mut abroad = buy("u", dec!(1), dec!(40));
    if let OrderIntent::Submit { instrument, .. } = &mut abroad {
        *instrument = id("AAPL");
    }
    for intent in [ioc, abroad, buy("f", dec!(0.5), dec!(40))] {
        assert!(venue.submit(&intent).await.is_err(), "{intent:?}");
    }
    assert!(venue.cancel("never-placed").await.is_err());
    assert!(server.0.lock().unwrap().seen.is_empty());
}

#[tokio::test]
async fn a_server_that_is_not_there_got_no_order() {
    // Nothing listens here once the listener is dropped.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let venue = venue(&url);
    for _ in 0..2 {
        let error = venue
            .submit(&buy("a", dec!(1), dec!(40)))
            .await
            .unwrap_err();
        assert!(matches!(error, VenueError::Disconnected(_)), "{error}");
    }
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
