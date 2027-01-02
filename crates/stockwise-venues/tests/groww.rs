//! Offline mock-server tests for `GrowwVenue` following official Groww Trade API v1 docs
//! (<https://groww.in/trade-api/docs>). Zero network access; all values are invented here.

use chrono::{DateTime, Duration, Utc};
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use stockwise_types::{
    Currency, ExecutionEvent, InstrumentId, OrderIntent, OrderType, Price, Qty, Side, TimeInForce,
};
use stockwise_venues::brokers::groww::{
    self, API_VERSION, RATE_LIMIT_PACE, build_submit_body, parse_instruments_csv,
};
use stockwise_venues::{
    ExecutionVenue, GrowwCredentials, GrowwVenue, LoginState, MemoryKeyring, Secret, SecretBackend,
    VenueError, open_execution_venue, session, venue_account_key,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const TOKEN: &str = "groww-secret-token-xyz-999";

#[derive(Clone)]
struct MockReply {
    status: u16,
    content_type: &'static str,
    retry_after: Option<&'static str>,
    body: String,
}

impl MockReply {
    fn json(status: u16, value: Value) -> Self {
        Self {
            status,
            content_type: "application/json",
            retry_after: None,
            body: value.to_string(),
        }
    }

    fn csv(body: &str) -> Self {
        Self {
            status: 200,
            content_type: "text/csv",
            retry_after: None,
            body: body.to_string(),
        }
    }

    fn rate_limited(retry_after: &'static str) -> Self {
        Self {
            status: 429,
            content_type: "application/json",
            retry_after: Some(retry_after),
            body: json!({
                "status": "FAILURE",
                "error": {"code": "GA429", "message": "too many requests"}
            })
            .to_string(),
        }
    }
}

#[derive(Debug, Clone)]
struct RecordedReq {
    method: String,
    target: String,
    headers: BTreeMap<String, String>,
    body: String,
}

#[derive(Default)]
struct State {
    replies: BTreeMap<String, VecDeque<MockReply>>,
    seen: Vec<RecordedReq>,
}

#[derive(Clone, Default)]
struct MockServer(Arc<Mutex<State>>);

impl MockServer {
    fn on(&self, path: &str, reply: MockReply) -> &Self {
        let mut st = self.0.lock().unwrap();
        st.replies
            .entry(path.to_string())
            .or_default()
            .push_back(reply);
        self
    }

    fn requests(&self) -> Vec<RecordedReq> {
        self.0.lock().unwrap().seen.clone()
    }

    async fn start(&self) -> (String, GrowwVenue) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let st = self.0.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let st = st.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let req = loop {
                        let mut buf = [0u8; 4096];
                        let Ok(n) = socket.read(&mut buf).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        raw.extend_from_slice(&buf[..n]);
                        let text = String::from_utf8_lossy(&raw);
                        let Some((head, body)) = text.split_once("\r\n\r\n") else {
                            continue;
                        };
                        let mut lines = head.lines();
                        let start = lines.next().unwrap_or_default();
                        let mut parts = start.split_whitespace();
                        let method = parts.next().unwrap_or_default().to_string();
                        let target = parts.next().unwrap_or_default().to_string();
                        let mut headers = BTreeMap::new();
                        let mut content_len = 0usize;
                        for line in lines {
                            if let Some((k, v)) = line.split_once(':') {
                                let kl = k.trim().to_ascii_lowercase();
                                let vt = v.trim().to_string();
                                if kl == "content-length" {
                                    content_len = vt.parse().unwrap_or(0);
                                }
                                headers.insert(kl, vt);
                            }
                        }
                        if body.len() >= content_len {
                            break RecordedReq {
                                method,
                                target,
                                headers,
                                body: body[..content_len].to_string(),
                            };
                        }
                    };
                    let path = req
                        .target
                        .split_once('?')
                        .map_or(req.target.as_str(), |(p, _)| p)
                        .to_string();
                    let reply = {
                        let mut st = st.lock().unwrap();
                        st.seen.push(req);
                        let q = st
                            .replies
                            .get_mut(&path)
                            .unwrap_or_else(|| panic!("no mock reply for {path}"));
                        if q.len() > 1 {
                            q.pop_front().unwrap()
                        } else {
                            q[0].clone()
                        }
                    };
                    let retry_hdr = reply
                        .retry_after
                        .map(|s| format!("Retry-After: {s}\r\n"))
                        .unwrap_or_default();
                    let resp = format!(
                        "HTTP/1.1 {} X\r\nContent-Type: {}\r\n{retry_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                        reply.status,
                        reply.content_type,
                        reply.body.len(),
                        reply.body
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });
        let venue = GrowwVenue::with_base_url(
            GrowwCredentials {
                access_token: Secret::new(TOKEN),
            },
            &base_url,
        )
        .unwrap()
        .with_instruments_url(format!("{base_url}/instruments/instrument.csv"));
        (base_url, venue)
    }
}

fn utc(raw: &str) -> DateTime<Utc> {
    raw.parse().unwrap()
}

fn limit_intent(exchange: &str, symbol: &str, id: &str) -> OrderIntent {
    OrderIntent::Submit {
        client_order_id: id.to_string(),
        instrument: InstrumentId::try_new(exchange, symbol).unwrap(),
        side: Side::Buy,
        qty: Qty::new(dec!(5)),
        order_type: OrderType::Limit {
            price: Price::try_new(dec!(2450.25)).unwrap(),
        },
        tif: TimeInForce::Day,
    }
}

#[tokio::test]
async fn holdings_positions_margins_send_groww_headers_and_parse_exact_decimals() {
    let srv = MockServer::default();
    srv.on(
        "/v1/holdings/user",
        MockReply::json(
            200,
            json!({
                "status": "SUCCESS",
                "payload": {
                    "holdings": [{
                        "isin": "INE002A01018",
                        "trading_symbol": "RELIANCE",
                        "quantity": 10,
                        "average_price": 2412.35,
                        "pledge_quantity": 2,
                        "demat_locked_quantity": 1,
                        "groww_locked_quantity": 0.5,
                        "repledge_quantity": 0,
                        "t1_quantity": 3,
                        "demat_free_quantity": 7,
                        "corporate_action_additional_quantity": 0,
                        "active_demat_transfer_quantity": 0
                    }]
                }
            }),
        ),
    )
    .on(
        "/v1/positions/user",
        MockReply::json(
            200,
            json!({
                "status": "SUCCESS",
                "payload": {
                    "positions": [
                        {
                            "trading_symbol": "TCS",
                            "exchange": "NSE",
                            "segment": "CASH",
                            "product": "CNC",
                            "symbol_isin": "INE467B01029",
                            "quantity": 4,
                            "net_price": 3890.75,
                            "credit_quantity": 4,
                            "credit_price": 3890.75,
                            "debit_quantity": 0,
                            "debit_price": 0,
                            "realised_pnl": 125.5
                        },
                        {
                            "trading_symbol": "CLOSED",
                            "exchange": "NSE",
                            "segment": "CASH",
                            "product": "MIS",
                            "quantity": 0,
                            "net_price": 100
                        }
                    ]
                }
            }),
        ),
    )
    .on(
        "/v1/margins/detail/user",
        MockReply::json(
            200,
            json!({
                "status": "SUCCESS",
                "payload": {
                    "clear_cash": 15234.55,
                    "net_margin_used": 3500,
                    "brokerage_and_charges": 20.15,
                    "collateral_used": 0,
                    "collateral_available": 5000,
                    "adhoc_margin": 0,
                    "equity_margin_details": {
                        "net_equity_margin_used": 1000,
                        "cnc_balance_available": 14234.55,
                        "mis_balance_available": 1000
                    },
                    "fno_margin_details": {
                        "net_fno_margin_used": 2500
                    }
                }
            }),
        ),
    );

    let (_, venue) = srv.start().await;
    assert_eq!(venue.pace(), RATE_LIMIT_PACE);

    let holdings = venue.holdings().await.unwrap();
    assert_eq!(holdings.len(), 1);
    assert_eq!(holdings[0].isin, "INE002A01018");
    assert_eq!(holdings[0].trading_symbol, "RELIANCE");
    assert_eq!(holdings[0].quantity, dec!(10));
    assert_eq!(holdings[0].average_price, dec!(2412.35));
    assert_eq!(holdings[0].groww_locked_quantity, dec!(0.5));
    assert_eq!(holdings[0].t1_quantity, dec!(3));

    let raw_pos = venue.positions_for_segment(Some("CASH")).await.unwrap();
    assert_eq!(raw_pos.len(), 2);
    assert_eq!(raw_pos[0].realised_pnl, dec!(125.5));

    let domain_pos = venue.positions().await.unwrap();
    assert_eq!(domain_pos.len(), 1);
    assert_eq!(domain_pos[0].instrument.symbol(), "TCS");
    assert_eq!(domain_pos[0].currency, Currency::INR);
    assert_eq!(domain_pos[0].lots[0].qty.as_decimal(), dec!(4));
    assert_eq!(domain_pos[0].lots[0].unit_cost.as_decimal(), dec!(3890.75));

    let margin = venue.margins().await.unwrap();
    assert_eq!(margin.clear_cash, dec!(15234.55));
    assert_eq!(margin.cnc_balance_available, Some(dec!(14234.55)));
    assert_eq!(margin.net_fno_margin_used, Some(dec!(2500)));

    let balances = venue.balances().await.unwrap();
    assert_eq!(balances.len(), 1);
    assert_eq!(balances[0].amount, dec!(15234.55));
    assert_eq!(balances[0].currency, Currency::INR);

    let reqs = srv.requests();
    for r in &reqs {
        assert_eq!(
            r.headers.get("authorization").map(String::as_str),
            Some(format!("Bearer {TOKEN}").as_str())
        );
        assert_eq!(
            r.headers.get("x-api-version").map(String::as_str),
            Some(API_VERSION)
        );
    }
    assert!(
        reqs.iter()
            .any(|r| r.target == "/v1/positions/user?segment=CASH")
    );
}

#[tokio::test]
async fn quote_5_level_depth_ltp_ohlc_and_candles_parse_exactly() {
    let srv = MockServer::default();
    srv.on(
        "/v1/live-data/quote",
        MockReply::json(
            200,
            json!({
                "status": "SUCCESS",
                "payload": {
                    "last_price": 2501.45,
                    "average_price": 2498.10,
                    "bid_price": 2501.40,
                    "bid_quantity": 100,
                    "offer_price": 2501.50,
                    "offer_quantity": 200,
                    "day_change": 12.35,
                    "day_change_perc": 0.50,
                    "ohlc": {"open": 2490.0, "high": 2510.25, "low": 2485.5, "close": 2489.1},
                    "depth": {
                        "buy": [
                            {"price": 2501.40, "quantity": 100},
                            {"price": 2501.35, "quantity": 250},
                            {"price": 2501.30, "quantity": 300},
                            {"price": 2501.25, "quantity": 400},
                            {"price": 2501.20, "quantity": 500},
                            {"price": 2501.15, "quantity": 600}
                        ],
                        "sell": [
                            {"price": 2501.50, "quantity": 120},
                            {"price": 2501.55, "quantity": 220},
                            {"price": 2501.60, "quantity": 320},
                            {"price": 2501.65, "quantity": 420},
                            {"price": 0, "quantity": 0}
                        ]
                    },
                    "volume": 123456,
                    "last_trade_time": 1735800000000_i64
                }
            }),
        ),
    )
    .on(
        "/v1/live-data/ltp",
        MockReply::json(
            200,
            json!({"status": "SUCCESS", "payload": {"NSE_RELIANCE": 2501.45, "NSE_TCS": 3890.2}}),
        ),
    )
    .on(
        "/v1/live-data/ohlc",
        MockReply::json(
            200,
            json!({
                "status": "SUCCESS",
                "payload": {
                    "NSE_RELIANCE": {"open": 2490.0, "high": 2510.25, "low": 2485.5, "close": 2489.1}
                }
            }),
        ),
    )
    .on(
        "/v1/historical/candle/range",
        MockReply::json(
            200,
            json!({
                "status": "SUCCESS",
                "payload": {
                    "candles": [[1735800000, 2490.1, 2510.25, 2485.5, 2501.45, 55000]],
                    "interval_in_minutes": 5
                }
            }),
        ),
    );

    let (_, venue) = srv.start().await;
    let q = venue.quote("NSE", "CASH", "RELIANCE").await.unwrap();
    assert_eq!(q.last_price.as_decimal(), dec!(2501.45));
    assert_eq!(q.ohlc.high, Some(dec!(2510.25)));
    assert_eq!(q.volume, Some(dec!(123456)));
    assert_eq!(q.depth_buy.len(), 5);
    assert_eq!(q.depth_sell.len(), 5);

    let book = q
        .to_order_book_l2(InstrumentId::try_new("NSE", "RELIANCE").unwrap(), 1_000)
        .unwrap();
    book.validate_not_crossed().unwrap();
    assert_eq!(book.bids.len(), 5);
    // Zero-price placeholder row is dropped.
    assert_eq!(book.asks.len(), 4);
    assert_eq!(book.best_bid().unwrap().as_decimal(), dec!(2501.40));
    assert_eq!(book.best_ask().unwrap().as_decimal(), dec!(2501.50));
    assert_eq!(book.spread(), Some(dec!(0.10)));

    let ltps = venue
        .ltp("CASH", &["NSE_RELIANCE", "NSE_TCS"])
        .await
        .unwrap();
    assert_eq!(ltps.get("NSE_RELIANCE"), Some(&dec!(2501.45)));
    assert_eq!(ltps.get("NSE_TCS"), Some(&dec!(3890.2)));

    let ohlcs = venue.ohlc("CASH", &["NSE_RELIANCE"]).await.unwrap();
    assert_eq!(ohlcs["NSE_RELIANCE"].low, Some(dec!(2485.5)));

    let candles = venue
        .historical_candles(
            "NSE",
            "CASH",
            "RELIANCE",
            "2025-01-02 09:15:00",
            "2025-01-02 15:30:00",
            5,
        )
        .await
        .unwrap();
    assert_eq!(candles.len(), 1);
    assert_eq!(candles[0].ts_secs, 1735800000);
    assert_eq!(candles[0].close.as_decimal(), dec!(2501.45));
    assert_eq!(candles[0].volume, dec!(55000));
}

#[tokio::test]
async fn instruments_csv_parses_cash_and_fno_rows() {
    let csv = concat!(
        "exchange,exchange_token,trading_symbol,groww_symbol,name,instrument_type,segment,lot_size,expiry_date,strike_price,tick_size\n",
        "NSE,2885,RELIANCE,NSE-RELIANCE,\"Reliance Industries, Ltd.\",EQ,CASH,1,,,0.05\n",
        "NSE,54321,NIFTY25JAN24500CE,NSE-NIFTY-25Jan25-24500-CE,NIFTY,CE,FNO,75,2025-01-30,24500,0.05\n",
    );
    let srv = MockServer::default();
    srv.on("/instruments/instrument.csv", MockReply::csv(csv));
    let (_, venue) = srv.start().await;

    let rows = venue.fetch_instruments_csv().await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].trading_symbol, "RELIANCE");
    assert_eq!(rows[0].name, "Reliance Industries, Ltd.");
    assert_eq!(rows[0].lot_size, Some(1));
    assert_eq!(rows[0].tick_size, Some(dec!(0.05)));
    assert_eq!(rows[1].instrument_type, "CE");
    assert_eq!(rows[1].segment, "FNO");
    assert_eq!(rows[1].lot_size, Some(75));
    assert_eq!(rows[1].strike_price, Some(dec!(24500)));

    assert!(parse_instruments_csv("bad_col\n1\n").is_err());
}

#[tokio::test]
async fn auth_errors_and_debug_redact_token_and_429_maps_rate_limited() {
    let srv = MockServer::default();
    srv.on(
        "/v1/holdings/user",
        MockReply::json(
            401,
            json!({"status": "FAILURE", "error": {"code": "GA401", "message": format!("bad token {TOKEN}")}}),
        ),
    )
    .on(
        "/v1/margins/detail/user",
        MockReply::json(
            403,
            json!({"status": "FAILURE", "error": {"code": "GA403", "message": format!("forbidden {TOKEN}")}}),
        ),
    )
    .on("/v1/live-data/quote", MockReply::rate_limited("3"))
    .on(
        "/v1/positions/user",
        MockReply::json(
            200,
            json!({"status": "FAILURE", "error": {"code": "GA001", "message": format!("echo {TOKEN}")}}),
        ),
    );

    let (_, venue) = srv.start().await;
    assert!(!format!("{venue:?}").contains(TOKEN));

    let e401 = venue.holdings().await.unwrap_err();
    assert!(matches!(e401, VenueError::Rejected { ref venue, .. } if venue == "groww"));
    assert!(!e401.to_string().contains(TOKEN));

    let e403 = venue.margins().await.unwrap_err();
    assert!(matches!(e403, VenueError::Rejected { ref venue, .. } if venue == "groww"));
    assert!(!e403.to_string().contains(TOKEN));

    let e429 = venue.quote("NSE", "CASH", "RELIANCE").await.unwrap_err();
    assert!(matches!(
        e429,
        VenueError::RateLimited { ref venue, retry_after_ms: Some(3000) } if venue == "groww"
    ));

    let e_fail = venue.positions_for_segment(None).await.unwrap_err();
    assert!(matches!(e_fail, VenueError::Rejected { ref venue, .. } if venue == "groww"));
    assert!(!e_fail.to_string().contains(TOKEN));
}

#[tokio::test]
async fn library_only_submit_cancel_and_reject_paper_contract() {
    let kr = MemoryKeyring::new();
    kr.set(
        &venue_account_key("groww"),
        &json!({"access_token": TOKEN}).to_string(),
    )
    .unwrap();
    assert!(matches!(
        open_execution_venue("groww", &kr, true),
        Err(VenueError::Unsupported(_))
    ));
    assert_eq!(
        open_execution_venue("groww", &kr, false).unwrap().id(),
        "groww"
    );

    // Reject fractional shares and unsupported exchange/TIF.
    let frac = OrderIntent::Submit {
        client_order_id: "groww-order-1".to_string(),
        instrument: InstrumentId::try_new("NSE", "RELIANCE").unwrap(),
        side: Side::Buy,
        qty: Qty::new(dec!(1.5)),
        order_type: OrderType::Market,
        tif: TimeInForce::Day,
    };
    assert!(matches!(
        build_submit_body(&frac),
        Err(VenueError::Rejected { ref venue, .. }) if venue == "groww"
    ));
    assert!(matches!(
        build_submit_body(&limit_intent("NYSE", "INFY", "groww-bad-ex")),
        Err(VenueError::Unsupported(_))
    ));

    let srv = MockServer::default();
    srv.on(
        "/v1/order/create",
        MockReply::json(
            200,
            json!({
                "status": "SUCCESS",
                "payload": {
                    "groww_order_id": "GMK39038RDT490CCVRO",
                    "order_status": "OPEN",
                    "order_reference_id": "groww-order-1"
                }
            }),
        ),
    )
    .on(
        "/v1/order/cancel",
        MockReply::json(
            200,
            json!({
                "status": "SUCCESS",
                "payload": {
                    "groww_order_id": "GMK39038RDT490CCVRO",
                    "order_status": "CANCELLED"
                }
            }),
        ),
    );
    let (_, venue) = srv.start().await;

    let accepted = venue
        .submit(&limit_intent("NSE", "RELIANCE", "groww-order-1"))
        .await
        .unwrap();
    assert_eq!(
        accepted,
        ExecutionEvent::Accepted {
            client_order_id: "groww-order-1".to_string(),
            venue_order_id: "GMK39038RDT490CCVRO".to_string(),
        }
    );

    let cancelled = venue.cancel("GMK39038RDT490CCVRO").await.unwrap();
    assert_eq!(
        cancelled,
        ExecutionEvent::Cancelled {
            client_order_id: "GMK39038RDT490CCVRO".to_string(),
        }
    );

    let reqs = srv.requests();
    let create_body: Value = serde_json::from_str(&reqs[0].body).unwrap();
    assert_eq!(create_body["trading_symbol"], "RELIANCE");
    assert_eq!(create_body["quantity"], 5);
    assert_eq!(create_body["order_type"], "LIMIT");
    assert_eq!(create_body["price"], "2450.25");
    assert_eq!(reqs[0].method, "POST");
    let cancel_body: Value = serde_json::from_str(&reqs[1].body).unwrap();
    assert_eq!(cancel_body["groww_order_id"], "GMK39038RDT490CCVRO");
    assert_eq!(cancel_body["segment"], "CASH");

    // Ensure helper module constant stays referenced.
    assert_eq!(groww::DEFAULT_BASE_URL, "https://api.groww.in");
}

#[test]
fn groww_session_expires_daily_at_six_am_ist_with_hashed_saved_at() {
    let kr = MemoryKeyring::new();
    let blob = r#"{"access_token":"opaque-groww-tok"}"#;
    let saved = utc("2026-12-22T03:30:00Z"); // 09:00 IST
    let expiry = utc("2026-12-23T00:30:00Z"); // 06:00 IST next day

    session::store_credentials("groww", blob, &kr, saved).unwrap();
    assert_eq!(kr.get("venue:groww").unwrap().unwrap(), blob);
    let saved_entry = kr.get("venue:groww:saved_at").unwrap().unwrap();
    assert!(!saved_entry.contains("opaque-groww-tok"));

    let active = session::login("groww", blob, &kr, saved).unwrap();
    assert_eq!(active.state, LoginState::Active);
    assert_eq!(active.expires_at, Some(expiry));

    let soon = session::login("groww", blob, &kr, expiry - Duration::minutes(30)).unwrap();
    assert_eq!(soon.state, LoginState::ExpiringSoon);

    let expired = session::login("groww", blob, &kr, expiry).unwrap();
    assert_eq!(expired.state, LoginState::Expired);
}
