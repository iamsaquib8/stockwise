//! Offline tests for OpenAlgo's read-only F&O (`DerivativeFeed`) adapter against a local mock
//! HTTP server on `127.0.0.1`. Field names follow <https://docs.openalgo.in>.

use chrono::NaiveDate;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use stockwise_types::{AssetClass, Currency, InstrumentId, OptionRight};
use stockwise_venues::{
    DerivativeFeed, OpenAlgoCredentials, OpenAlgoVenue, Secret, VenueError, resolve_fo_underlying,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const KEY: &str = "fo-secret-key-9876";

#[derive(Clone)]
enum Reply {
    Json(u16, Value),
    Text(u16, &'static str),
}

fn ok(body: Value) -> Reply {
    Reply::Json(200, body)
}

#[derive(Default)]
struct Script {
    replies: BTreeMap<&'static str, VecDeque<Reply>>,
    seen: Vec<(String, Value, Instant)>,
}

#[derive(Clone, Default)]
struct Server(Arc<Mutex<Script>>);

impl Server {
    fn on(&self, path: &'static str, reply: Reply) -> &Self {
        self.0
            .lock()
            .unwrap()
            .replies
            .entry(path)
            .or_default()
            .push_back(reply);
        self
    }

    fn sent(&self, path: &str) -> Vec<Value> {
        self.0
            .lock()
            .unwrap()
            .seen
            .iter()
            .filter(|(p, _, _)| p == path)
            .map(|(_, body, _)| body.clone())
            .collect()
    }

    fn timestamps(&self) -> Vec<Instant> {
        self.0
            .lock()
            .unwrap()
            .seen
            .iter()
            .map(|(_, _, t)| *t)
            .collect()
    }

    async fn start(&self) -> OpenAlgoVenue {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let script = self.0.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let script = script.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let (path, body) = loop {
                        let mut chunk = [0; 8192];
                        let n = socket.read(&mut chunk).await.unwrap();
                        assert!(n > 0, "request ended early");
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
                    let arrived = Instant::now();
                    let reply = {
                        let mut script = script.lock().unwrap();
                        script.seen.push((path.clone(), body, arrived));
                        let queue = script
                            .replies
                            .get_mut(path.as_str())
                            .expect("no reply queued");
                        if queue.len() > 1 {
                            queue.pop_front().unwrap()
                        } else {
                            queue[0].clone()
                        }
                    };
                    let (status, body) = match reply {
                        Reply::Json(status, body) => (status, body.to_string()),
                        Reply::Text(status, body) => (status, body.to_string()),
                    };
                    let response = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        OpenAlgoVenue::new(OpenAlgoCredentials {
            api_key: Secret::new(KEY),
            url,
        })
        .unwrap()
    }
}

fn id(raw: &str) -> InstrumentId {
    raw.parse().unwrap()
}

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

fn sample_leg(symbol: &str, label: &str, ltp: Value, bid: Value, ask: Value) -> Value {
    json!({
        "symbol": symbol,
        "label": label,
        "ltp": ltp,
        "bid": bid,
        "ask": ask,
        "bid_qty": 130,
        "ask_qty": 65,
        "open": "115.05",
        "high": "130.10",
        "low": "110.00",
        "prev_close": "118.25",
        "volume": 1195800,
        "oi": 0,
        "lotsize": 65,
        "tick_size": "0.05"
    })
}

fn sample_chain_response(rows: Value) -> Value {
    json!({
        "status": "success",
        "underlying": "NIFTY",
        "underlying_symbol": "NIFTY",
        "underlying_exchange": "NSE_INDEX",
        "underlying_ltp": "26215.55",
        "underlying_prev_close": "26150.30",
        "expiry_date": "30DEC25",
        "expiry_ts": 1767087000,
        "server_ts": 1766115900,
        "atm_strike": "26200.00",
        "quotes_included": true,
        "greeks_included": false,
        "chain": rows
    })
}

#[test]
fn maps_supported_indian_fo_underlyings_and_fails_closed_otherwise() {
    let valid = [
        ("NIFTY", "NIFTY", "NSE_INDEX", "NFO"),
        ("BANKNIFTY", "BANKNIFTY", "NSE_INDEX", "NFO"),
        ("FINNIFTY", "FINNIFTY", "NSE_INDEX", "NFO"),
        ("MIDCPNIFTY", "MIDCPNIFTY", "NSE_INDEX", "NFO"),
        ("^NSEI", "NIFTY", "NSE_INDEX", "NFO"),
        ("^NSEBANK", "BANKNIFTY", "NSE_INDEX", "NFO"),
        ("NSE_INDEX:NIFTY", "NIFTY", "NSE_INDEX", "NFO"),
        ("NSE_INDEX:NIFTYNXT50", "NIFTYNXT50", "NSE_INDEX", "NFO"),
        ("NSE:^NSEI", "NIFTY", "NSE_INDEX", "NFO"),
        ("SENSEX", "SENSEX", "BSE_INDEX", "BFO"),
        ("BANKEX", "BANKEX", "BSE_INDEX", "BFO"),
        ("^BSESN", "SENSEX", "BSE_INDEX", "BFO"),
        ("BSE_INDEX:SENSEX", "SENSEX", "BSE_INDEX", "BFO"),
        ("BSE:^BSESN", "SENSEX", "BSE_INDEX", "BFO"),
        ("RELIANCE", "RELIANCE", "NSE", "NFO"),
        ("RELIANCE.NS", "RELIANCE", "NSE", "NFO"),
        ("NSE:RELIANCE", "RELIANCE", "NSE", "NFO"),
        ("TCS.BO", "TCS", "BSE", "BFO"),
        ("BSE:TCS", "TCS", "BSE", "BFO"),
        ("TCS", "TCS", "NSE", "NFO"),
        ("SBIN", "SBIN", "NSE", "NFO"),
    ];
    for (raw, sym, chain_ex, fo_ex) in valid {
        let mapped = resolve_fo_underlying(&id(raw)).unwrap();
        assert_eq!(mapped.symbol, sym, "{raw}");
        assert_eq!(mapped.chain_exchange, chain_ex, "{raw}");
        assert_eq!(mapped.fo_exchange, fo_ex, "{raw}");
        assert_eq!(mapped.underlying.venue(), chain_ex, "{raw}");
        assert_eq!(mapped.underlying.symbol(), sym, "{raw}");
    }

    let invalid = [
        "AAPL",
        "MSFT",
        "NASDAQ:AAPL",
        "ALPACA:SPY",
        "BINANCE:BTCUSDT",
        "BTC-USD",
        "VOD.L",
        "SAP.DE",
        "^GSPC",
        "^FTSE",
        "GC=F",
        "EURUSD=X",
        "NSE:RELIANCE.BO",
        "BSE:RELIANCE.NS",
        "INFY",
        "UNKNOWN",
    ];
    for raw in invalid {
        assert!(
            resolve_fo_underlying(&id(raw)).is_err(),
            "{raw} should fail closed"
        );
    }
}

#[tokio::test]
async fn fetch_expiries_parses_sorts_dedups_and_handles_errors() {
    let server = Server::default();
    server
        .on(
            "expiry",
            ok(json!({
                "status": "success",
                "message": "ok",
                "data": ["30-DEC-25", "17-JUL-25", "17-JUL-25", "27-JAN-26"]
            })),
        )
        .on(
            "expiry",
            ok(json!({"status": "success", "data": ["25-SEP-25"]})),
        )
        .on(
            "expiry",
            ok(json!({"status": "success", "data": ["2025-12-30"]})),
        )
        .on("expiry", Reply::Text(429, "slow down"))
        .on(
            "expiry",
            Reply::Json(
                401,
                json!({
                    "status": "error",
                    "message": format!("bad key {}\u{7}{}", &KEY[..5], &KEY[5..])
                }),
            ),
        );
    let venue = server.start().await;

    let options = venue.fetch_expiries(&id("NIFTY"), false).await.unwrap();
    assert_eq!(
        options,
        vec![d(2025, 7, 17), d(2025, 12, 30), d(2026, 1, 27)]
    );
    let futures = venue.fetch_expiries(&id("SENSEX"), true).await.unwrap();
    assert_eq!(futures, vec![d(2025, 9, 25)]);

    assert_eq!(
        server.sent("expiry"),
        vec![
            json!({"apikey": KEY, "symbol": "NIFTY", "exchange": "NFO", "instrumenttype": "options"}),
            json!({"apikey": KEY, "symbol": "SENSEX", "exchange": "BFO", "instrumenttype": "futures"}),
        ]
    );

    assert!(matches!(
        venue.fetch_expiries(&id("NIFTY"), false).await,
        Err(VenueError::Parse(_))
    ));
    assert!(matches!(
        venue.fetch_expiries(&id("NIFTY"), false).await,
        Err(VenueError::RateLimited { .. })
    ));
    let auth_err = venue
        .fetch_expiries(&id("NIFTY"), false)
        .await
        .unwrap_err()
        .to_string();
    assert!(!auth_err.contains(KEY), "{auth_err}");
    assert!(auth_err.contains("[key]"), "{auth_err}");
}

#[tokio::test]
async fn fetch_option_chain_preserves_decimals_honest_timestamps_and_zero_prices() {
    let rows = json!([
        {
            "strike": "26200.00",
            "ce": sample_leg("NIFTY30DEC2526200CE", "ATM", json!("120.35"), json!("120.20"), json!("120.50")),
            "pe": null
        },
        {
            "strike": 26100.0,
            "ce": sample_leg("NIFTY30DEC2526100CE", "ITM1", json!(0), json!("0.0"), json!(0)),
            "pe": sample_leg("NIFTY30DEC2526100PE", "OTM1", json!("193.05"), json!("192.55"), json!("193.55"))
        }
    ]);
    let server = Server::default();
    server.on("optionchain", ok(sample_chain_response(rows)));
    let venue = server.start().await;

    let chain = venue
        .fetch_option_chain(&id("^NSEI"), d(2025, 12, 30), Some(10))
        .await
        .unwrap();
    chain.validate().unwrap();
    assert_eq!(chain.source, "openalgo");
    assert_eq!(chain.underlying, id("NSE_INDEX:NIFTY"));
    assert_eq!(chain.underlying_ltp.unwrap().as_decimal(), dec!(26215.55));
    assert_eq!(
        chain.underlying_prev_close.unwrap().as_decimal(),
        dec!(26150.30)
    );
    assert_eq!(chain.atm_strike.unwrap().as_decimal(), dec!(26200.00));
    assert_eq!(chain.expiry_ts_ns, Some(1_767_087_000_000_000_000));
    assert_eq!(chain.server_ts_ns, Some(1_766_115_900_000_000_000));
    assert!(chain.fetched_ts_ns > 0);

    // Rows sorted ascending by strike.
    assert_eq!(chain.rows.len(), 2);
    assert_eq!(chain.rows[0].strike.as_decimal(), dec!(26100.0));
    assert_eq!(chain.rows[1].strike.as_decimal(), dec!(26200.00));

    // Zero prices become None while zero OI stays Some(0).
    let ce_26100 = chain.rows[0].call.as_ref().unwrap();
    assert_eq!(ce_26100.ltp, None);
    assert_eq!(ce_26100.bid, None);
    assert_eq!(ce_26100.ask, None);
    assert_eq!(ce_26100.open_interest, Some(dec!(0)));
    assert_eq!(ce_26100.volume, Some(dec!(1195800)));
    assert_eq!(ce_26100.quoted_ts_ns, None);
    assert_eq!(ce_26100.server_ts_ns, Some(1_766_115_900_000_000_000));
    assert_eq!(ce_26100.contract.label.as_deref(), Some("ITM1"));
    assert_eq!(ce_26100.contract.lot_size.as_decimal(), dec!(65));
    assert_eq!(ce_26100.contract.tick_size.as_decimal(), dec!(0.05));
    assert_eq!(ce_26100.contract.quote_currency, Currency::INR);
    assert_eq!(
        ce_26100.contract.asset_class,
        AssetClass::OptionContract {
            expiry: d(2025, 12, 30),
            strike: ce_26100.contract.asset_class_strike().unwrap(),
            right: OptionRight::Call,
        }
    );

    let ce_26200 = chain.rows[1].call.as_ref().unwrap();
    assert_eq!(ce_26200.ltp.unwrap().as_decimal(), dec!(120.35));
    assert_eq!(ce_26200.spread(), Some(dec!(0.30)));
    assert_eq!(ce_26200.quoted_ts_ns, None);
    assert!(chain.rows[1].put.is_none());

    // Without strike_count, the field is omitted.
    let _ = venue
        .fetch_option_chain(&id("NIFTY"), d(2025, 12, 30), None)
        .await
        .unwrap();

    let sent = server.sent("optionchain");
    assert_eq!(
        sent,
        vec![
            json!({
                "apikey": KEY,
                "underlying": "NIFTY",
                "exchange": "NSE_INDEX",
                "expiry_date": "30DEC25",
                "strike_count": 10
            }),
            json!({
                "apikey": KEY,
                "underlying": "NIFTY",
                "exchange": "NSE_INDEX",
                "expiry_date": "30DEC25"
            }),
        ]
    );
    // Pacing keeps consecutive requests at least ~125ms apart.
    let ts = server.timestamps();
    assert!(ts.len() == 2);
    assert!(
        ts[1].duration_since(ts[0]) >= Duration::from_millis(100),
        "expected >= 125ms pacing, got {:?}",
        ts[1].duration_since(ts[0])
    );

    // strike_count = 0 is rejected before hitting the server.
    assert!(matches!(
        venue
            .fetch_option_chain(&id("NIFTY"), d(2025, 12, 30), Some(0))
            .await,
        Err(VenueError::Rejected { .. })
    ));
    assert_eq!(server.sent("optionchain").len(), 2);
}

#[tokio::test]
async fn fetch_option_chain_rejects_malformed_lot_tick_crossed_book_and_auth_errors() {
    let mut missing_lot = sample_leg("NIFTY30DEC2526100CE", "ATM", json!(10), json!(9), json!(11));
    missing_lot.as_object_mut().unwrap().remove("lotsize");

    let mut zero_tick = sample_leg("NIFTY30DEC2526100CE", "ATM", json!(10), json!(9), json!(11));
    zero_tick["tick_size"] = json!(0);

    let crossed = sample_leg(
        "NIFTY30DEC2526100CE",
        "ATM",
        json!(10),
        json!(12),
        json!(11),
    );

    let mut neg_oi = sample_leg("NIFTY30DEC2526100CE", "ATM", json!(10), json!(9), json!(11));
    neg_oi["oi"] = json!(-5);

    let mut wrong_expiry = sample_chain_response(json!([]));
    wrong_expiry["expiry_date"] = json!("27JAN26");

    let server = Server::default();
    for leg in [missing_lot, zero_tick, crossed, neg_oi] {
        server.on(
            "optionchain",
            ok(sample_chain_response(
                json!([{"strike": 26100, "ce": leg, "pe": null}]),
            )),
        );
    }
    server
        .on("optionchain", ok(wrong_expiry))
        .on("optionchain", Reply::Text(429, "limit"))
        .on(
            "optionchain",
            Reply::Json(
                403,
                json!({"status": "error", "message": format!("nope {KEY}")}),
            ),
        );
    let venue = server.start().await;

    for case in 0..5 {
        assert!(
            matches!(
                venue
                    .fetch_option_chain(&id("NIFTY"), d(2025, 12, 30), None)
                    .await,
                Err(VenueError::Parse(_))
            ),
            "case {case}"
        );
    }
    assert!(matches!(
        venue
            .fetch_option_chain(&id("NIFTY"), d(2025, 12, 30), None)
            .await,
        Err(VenueError::RateLimited { .. })
    ));
    let err = venue
        .fetch_option_chain(&id("NIFTY"), d(2025, 12, 30), None)
        .await
        .unwrap_err()
        .to_string();
    assert!(!err.contains(KEY), "{err}");
    assert!(err.contains("[key]"), "{err}");
}

#[tokio::test]
async fn fetch_future_quote_validates_symbol_metadata_and_keeps_quoted_ts_none() {
    let good_symbol = json!({
        "status": "success",
        "data": {
            "symbol": "NIFTY30DEC25FUT",
            "exchange": "NFO",
            "instrumenttype": "FUT",
            "expiry": "30-DEC-25",
            "lotsize": 65,
            "tick_size": "0.10"
        }
    });
    let good_quote = json!({
        "status": "success",
        "data": {
            "open": "26200.00",
            "high": "26350.50",
            "low": "26150.25",
            "ltp": "26310.75",
            "bid": "26310.00",
            "ask": "26311.50",
            "prev_close": "26180.00",
            "volume": 500000,
            "oi": 1200000
        }
    });

    let mut wrong_type = good_symbol.clone();
    wrong_type["data"]["instrumenttype"] = json!("CE");

    let mut wrong_expiry = good_symbol.clone();
    wrong_expiry["data"]["expiry"] = json!("27-JAN-26");

    let mut crossed_quote = good_quote.clone();
    crossed_quote["data"]["bid"] = json!("26312.00");
    crossed_quote["data"]["ask"] = json!("26311.00");

    let server = Server::default();
    server
        .on("symbol", ok(good_symbol.clone()))
        .on("symbol", ok(wrong_type))
        .on("symbol", ok(wrong_expiry))
        .on("symbol", ok(good_symbol))
        .on("quotes", ok(good_quote))
        .on("quotes", ok(crossed_quote));
    let venue = server.start().await;

    let quote = venue
        .fetch_future_quote(&id("NIFTY"), d(2025, 12, 30))
        .await
        .unwrap();
    quote.validate().unwrap();
    assert_eq!(quote.contract.id, id("NFO:NIFTY30DEC25FUT"));
    assert_eq!(quote.contract.underlying, id("NSE_INDEX:NIFTY"));
    assert_eq!(
        quote.contract.asset_class,
        AssetClass::Future {
            expiry: d(2025, 12, 30)
        }
    );
    assert_eq!(quote.contract.lot_size.as_decimal(), dec!(65));
    assert_eq!(quote.contract.tick_size.as_decimal(), dec!(0.10));
    assert_eq!(quote.ltp.unwrap().as_decimal(), dec!(26310.75));
    assert_eq!(quote.spread(), Some(dec!(1.50)));
    assert_eq!(quote.volume, Some(dec!(500000)));
    assert_eq!(quote.open_interest, Some(dec!(1200000)));
    assert_eq!(quote.quoted_ts_ns, None);
    assert_eq!(quote.server_ts_ns, None);
    assert!(quote.fetched_ts_ns > 0);

    let ts = server.timestamps();
    assert!(ts.len() == 2);
    assert!(
        ts[1].duration_since(ts[0]) >= Duration::from_millis(100),
        "expected >= 125ms pacing between /symbol and /quotes, got {:?}",
        ts[1].duration_since(ts[0])
    );

    assert_eq!(
        server.sent("symbol")[0],
        json!({"apikey": KEY, "symbol": "NIFTY30DEC25FUT", "exchange": "NFO"})
    );
    assert_eq!(
        server.sent("quotes")[0],
        json!({"apikey": KEY, "symbol": "NIFTY30DEC25FUT", "exchange": "NFO"})
    );

    // Non-FUT instrumenttype rejected before hitting /quotes.
    assert!(matches!(
        venue
            .fetch_future_quote(&id("NIFTY"), d(2025, 12, 30))
            .await,
        Err(VenueError::Parse(_))
    ));
    // Mismatched expiry rejected before hitting /quotes.
    assert!(matches!(
        venue
            .fetch_future_quote(&id("NIFTY"), d(2025, 12, 30))
            .await,
        Err(VenueError::Parse(_))
    ));
    assert_eq!(server.sent("quotes").len(), 1);
    // Crossed bid/ask rejected.
    assert!(matches!(
        venue
            .fetch_future_quote(&id("NIFTY"), d(2025, 12, 30))
            .await,
        Err(VenueError::Parse(_))
    ));
}

trait AssetClassStrikeExt {
    fn asset_class_strike(&self) -> Option<stockwise_types::Price>;
}

impl AssetClassStrikeExt for stockwise_types::DerivativeContract {
    fn asset_class_strike(&self) -> Option<stockwise_types::Price> {
        match self.asset_class {
            AssetClass::OptionContract { strike, .. } => Some(strike),
            _ => None,
        }
    }
}
