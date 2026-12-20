//! 100% offline deterministic unit tests for feeds, router, reconnect policy, and brokers.

use rust_decimal_macros::dec;
use std::time::Duration;
use stockwise_types::{
    Currency, ExecutionEvent, InstrumentId, OrderIntent, OrderType, Price, Qty, Side, TimeInForce,
};
use stockwise_venues::brokers::{alpaca, angel, dhan, fyers, ibkr, upstox, zerodha};
use stockwise_venues::feeds::{binance, coinbase, yahoo};
use stockwise_venues::{
    AlpacaCredentials, AlpacaVenue, AngelCredentials, AngelVenue, DhanCredentials, DhanVenue,
    ExecutionVenue, FyersCredentials, FyersVenue, IbkrConfig, IbkrVenue, MemoryKeyring,
    ReconnectPolicy, Secret, SecretBackend, UpstoxCredentials, UpstoxVenue, VenueError,
    ZerodhaCredentials, ZerodhaVenue, build_venue_catalog, kite_checksum, open_execution_venue,
    route_venue, venue_account_key,
};

fn sample_limit_intent(venue: &str, symbol: &str, client_id: &str) -> OrderIntent {
    OrderIntent::Submit {
        client_order_id: client_id.to_string(),
        instrument: InstrumentId::try_new(venue, symbol).unwrap(),
        side: Side::Buy,
        qty: Qty::new(dec!(2)),
        order_type: OrderType::Limit {
            price: Price::try_new(dec!(123.45)).unwrap(),
        },
        tif: TimeInForce::Day,
    }
}

#[test]
fn binance_symbol_normalization_and_quote_bars_book_parsing() {
    let btc_dash: InstrumentId = "AUTO:BTC-USD".parse().unwrap();
    let btc_usdt: InstrumentId = "BINANCE:BTCUSDT".parse().unwrap();
    let eth_usdc: InstrumentId = "BINANCE:ETH-USDC".parse().unwrap();
    let sol_slash: InstrumentId = "AUTO:SOL/USDT".parse().unwrap();
    assert_eq!(binance::normalize_symbol(&btc_dash), "BTCUSDT");
    assert_eq!(binance::normalize_symbol(&btc_usdt), "BTCUSDT");
    assert_eq!(binance::normalize_symbol(&eth_usdc), "ETHUSDC");
    assert_eq!(binance::normalize_symbol(&sol_slash), "SOLUSDT");

    let quote_json = r#"{
        "symbol": "BTCUSDT",
        "bidPrice": "64123.45000000",
        "bidQty": "1.25000000",
        "askPrice": "64124.55000000",
        "askQty": "0.75000000"
    }"#;
    let tick = binance::parse_quote_json(quote_json, &btc_usdt, 1_000).unwrap();
    assert_eq!(tick.bid.unwrap().as_decimal(), dec!(64123.45000000));
    assert_eq!(tick.ask.unwrap().as_decimal(), dec!(64124.55000000));
    assert_eq!(tick.last.as_decimal(), dec!(64124.00000000));
    assert_eq!(tick.size.as_decimal(), dec!(1.25000000));

    let klines_json = r#"[
        [1700000000000, "64000.10", "64250.90", "63950.05", "64100.55", "12.34567890", 1700000059999, "0", 10, "0", "0", "0"],
        [1700000060000, "64100.55", "64300.00", "64080.00", "64220.25", "8.50000000", 1700000119999, "0", 8, "0", "0", "0"]
    ]"#;
    let bars = binance::parse_bars_json(klines_json, &btc_usdt).unwrap();
    assert_eq!(bars.len(), 2);
    assert_eq!(bars[0].open.as_decimal(), dec!(64000.10));
    assert_eq!(bars[0].volume, dec!(12.34567890));
    assert_eq!(bars[1].close.as_decimal(), dec!(64220.25));
    assert_eq!(bars[0].open_ts_ns, 1_700_000_000_000_000_000);

    let depth_json = r#"{
        "lastUpdateId": 42,
        "bids": [["64120.12345678", "2.5"], ["64119.00", "1.0"]],
        "asks": [["64121.87654321", "1.2"], ["64122.00", "3.0"]]
    }"#;
    let book = binance::parse_book_json(depth_json, &btc_usdt, 2_000).unwrap();
    assert_eq!(book.best_bid().unwrap().as_decimal(), dec!(64120.12345678));
    assert_eq!(book.best_ask().unwrap().as_decimal(), dec!(64121.87654321));
    assert!(book.validate_not_crossed().is_ok());

    assert_eq!(binance::map_interval("1m").unwrap(), "1m");
    assert_eq!(binance::map_interval("5m").unwrap(), "5m");
    assert_eq!(binance::map_interval("15m").unwrap(), "15m");
    assert_eq!(binance::map_interval("1h").unwrap(), "1h");
    assert_eq!(binance::map_interval("1d").unwrap(), "1d");
    assert!(matches!(
        binance::map_interval("3w"),
        Err(VenueError::Unsupported(_))
    ));
}

#[test]
fn coinbase_quote_bars_sorted_ascending_and_book_parsing() {
    let sol: InstrumentId = "COINBASE:SOL-USD".parse().unwrap();
    assert_eq!(coinbase::normalize_product_id(&sol), "SOL-USD");
    assert_eq!(
        coinbase::normalize_product_id(&"AUTO:ETHUSDT".parse().unwrap()),
        "ETH-USDT"
    );
    assert_eq!(coinbase::map_granularity("1m").unwrap(), 60);
    assert_eq!(coinbase::map_granularity("5m").unwrap(), 300);
    assert_eq!(coinbase::map_granularity("15m").unwrap(), 900);
    assert_eq!(coinbase::map_granularity("1h").unwrap(), 3600);
    assert_eq!(coinbase::map_granularity("1d").unwrap(), 86400);

    let ticker_json = r#"{
        "price": "155.125",
        "size": "4.5",
        "bid": "155.10",
        "ask": "155.15"
    }"#;
    let tick = coinbase::parse_quote_json(ticker_json, &sol, 999).unwrap();
    assert_eq!(tick.last.as_decimal(), dec!(155.125));
    assert_eq!(tick.bid.unwrap().as_decimal(), dec!(155.10));
    assert_eq!(tick.ask.unwrap().as_decimal(), dec!(155.15));

    // Deliberately descending order (Coinbase returns newest-first)
    let candles_json = r#"[
        [1700000300, 154.0, 156.5, 155.0, 156.0, 100.25],
        [1700000000, 153.5, 155.2, 154.0, 155.0, 88.75]
    ]"#;
    let bars = coinbase::parse_bars_json(candles_json, &sol, 300).unwrap();
    assert_eq!(bars.len(), 2);
    assert!(bars[0].open_ts_ns < bars[1].open_ts_ns);
    assert_eq!(bars[0].close.as_decimal(), dec!(155.0));
    assert_eq!(bars[1].high.as_decimal(), dec!(156.5));

    let book_json = r#"{
        "bids": [["155.10", "10.0", 2], ["155.05", "5.0", 1]],
        "asks": [["155.15", "8.0", 3], ["155.20", "12.0", 4]]
    }"#;
    let book = coinbase::parse_book_json(book_json, &sol, 1_234, 1).unwrap();
    assert_eq!(book.bids.len(), 1);
    assert_eq!(book.asks.len(), 1);
    assert_eq!(book.best_bid().unwrap().as_decimal(), dec!(155.10));
    assert_eq!(book.best_ask().unwrap().as_decimal(), dec!(155.15));
}

#[test]
fn yahoo_symbol_normalization_and_us_and_nse_chart_parsing() {
    let nse_rel: InstrumentId = "NSE:RELIANCE".parse().unwrap();
    let bse_tcs: InstrumentId = "BSE:TCS".parse().unwrap();
    let aapl: InstrumentId = "NASDAQ:AAPL".parse().unwrap();
    let auto_ns: InstrumentId = "AUTO:INFY.NS".parse().unwrap();
    assert_eq!(yahoo::normalize_symbol(&nse_rel), "RELIANCE.NS");
    assert_eq!(yahoo::normalize_symbol(&bse_tcs), "TCS.BO");
    assert_eq!(yahoo::normalize_symbol(&aapl), "AAPL");
    assert_eq!(yahoo::normalize_symbol(&auto_ns), "INFY.NS");

    let us_chart = r#"{
        "chart": {
            "result": [{
                "meta": {
                    "symbol": "AAPL",
                    "regularMarketPrice": 189.1234567,
                    "regularMarketVolume": 50234100,
                    "regularMarketTime": 1700000000,
                    "bid": 189.10,
                    "ask": 189.15
                },
                "timestamp": [1700000000, 1700086400],
                "indicators": {
                    "quote": [{
                        "open": [188.0, 189.0],
                        "high": [190.25, 191.5],
                        "low": [187.5, 188.8],
                        "close": [189.12, 190.95],
                        "volume": [100000, 200000]
                    }]
                }
            }],
            "error": null
        }
    }"#;
    let tick = yahoo::parse_chart_quote_json(us_chart, &aapl).unwrap();
    assert_eq!(tick.last.as_decimal(), dec!(189.1234567));
    assert_eq!(tick.size.as_decimal(), dec!(50234100));

    let bars = yahoo::parse_chart_bars_json(us_chart, &aapl, 86_400).unwrap();
    assert_eq!(bars.len(), 2);
    assert_eq!(bars[0].open.as_decimal(), dec!(188.0));
    assert_eq!(bars[1].close.as_decimal(), dec!(190.95));

    // Indian NSE fixture with a null gap candle that must be skipped cleanly
    let nse_chart = r#"{
        "chart": {
            "result": [{
                "meta": {
                    "symbol": "RELIANCE.NS",
                    "regularMarketPrice": 2950.55,
                    "regularMarketVolume": 1234567,
                    "regularMarketTime": 1700000000
                },
                "timestamp": [1700000000, 1700086400],
                "indicators": {
                    "quote": [{
                        "open": [2940.00, null],
                        "high": [2960.75, null],
                        "low": [2935.25, null],
                        "close": [2950.55, null],
                        "volume": [1234567, null]
                    }]
                }
            }],
            "error": null
        }
    }"#;
    let nse_tick = yahoo::parse_chart_quote_json(nse_chart, &nse_rel).unwrap();
    assert_eq!(nse_tick.last.as_decimal(), dec!(2950.55));
    let nse_bars = yahoo::parse_chart_bars_json(nse_chart, &nse_rel, 86_400).unwrap();
    assert_eq!(nse_bars.len(), 1);
    assert_eq!(nse_bars[0].high.as_decimal(), dec!(2960.75));
}

#[test]
fn router_selects_expected_keyless_venue_for_all_asset_types() {
    assert_eq!(route_venue(&"BINANCE:BTCUSDT".parse().unwrap()), "binance");
    assert_eq!(
        route_venue(&"COINBASE:ETH-USD".parse().unwrap()),
        "coinbase"
    );
    assert_eq!(route_venue(&"AUTO:BTC-USD".parse().unwrap()), "coinbase");
    assert_eq!(route_venue(&"AUTO:SOL-USD".parse().unwrap()), "coinbase");
    assert_eq!(route_venue(&"AUTO:ETHUSDT".parse().unwrap()), "binance");
    assert_eq!(route_venue(&"AUTO:SOLUSDT".parse().unwrap()), "binance");
    assert_eq!(route_venue(&"AUTO:AAPL".parse().unwrap()), "yahoo");
    assert_eq!(route_venue(&"NASDAQ:NVDA".parse().unwrap()), "yahoo");
    assert_eq!(route_venue(&"NSE:INFY".parse().unwrap()), "yahoo");
    assert_eq!(route_venue(&"AUTO:RELIANCE.NS".parse().unwrap()), "yahoo");
}

#[test]
fn reconnect_policy_backoff_is_deterministic_and_capped() {
    let policy = ReconnectPolicy::new(500, 4_000, Some(5));
    assert_eq!(policy.delay_for_attempt(0), Duration::from_millis(500));
    assert_eq!(policy.delay_for_attempt(1), Duration::from_millis(1_000));
    assert_eq!(policy.delay_for_attempt(2), Duration::from_millis(2_000));
    assert_eq!(policy.delay_for_attempt(3), Duration::from_millis(4_000));
    assert_eq!(policy.delay_for_attempt(4), Duration::from_millis(4_000));
    assert_eq!(policy.delay_for_attempt(100), Duration::from_millis(4_000));
    assert!(policy.should_retry(4));
    assert!(!policy.should_retry(5));
}

#[test]
fn zerodha_kite_checksum_matches_sha256_vector() {
    // sha256("api123req456sec789") computed independently
    let sum = kite_checksum("api123", "req456", "sec789");
    assert_eq!(sum.len(), 64);
    assert_eq!(sum, stockwise_venues::sha256_hex("api123req456sec789"));
    assert_eq!(
        sum,
        "a01e2e6762c829ad33e9160593d5856aa1ddcdd527bc8a65de15802647758b44"
    );
}

#[test]
fn ibkr_tcp_frame_roundtrip_and_handshake_and_order_builders() {
    let handshake = ibkr::build_default_handshake().unwrap();
    assert!(handshake.starts_with(b"API\0"));
    let (ver, consumed) = ibkr::decode_frame(&handshake[4..]).unwrap();
    assert_eq!(ver, b"v100..176");
    assert_eq!(consumed, handshake.len() - 4);

    let intent = sample_limit_intent("NASDAQ", "AAPL", "cid-ib-1");
    let fields = ibkr::build_place_order_fields(77, &intent).unwrap();
    assert_eq!(fields[0], "3");
    assert_eq!(fields[1], "77");
    assert_eq!(fields[3], "AAPL");
    assert_eq!(fields[7], "BUY");
    assert_eq!(fields[9], "LMT");
    assert_eq!(fields[10], "123.45");

    let encoded = ibkr::encode_frame(&ibkr::encode_nul_fields(&fields)).unwrap();
    let (payload, used) = ibkr::decode_frame(&encoded).unwrap();
    assert_eq!(used, encoded.len());
    assert_eq!(ibkr::decode_nul_fields(&payload), fields);

    assert_eq!(ibkr::build_cancel_order_fields(77)[0], "4");
    assert_eq!(ibkr::build_req_positions_fields(), vec!["61", "1"]);
    assert!(ibkr::decode_frame(&[0, 0]).is_err());
    assert!(ibkr::decode_frame(&[0, 0, 0, 10, 1, 2]).is_err());
}

#[tokio::test]
async fn ibkr_venue_reports_disconnected_when_tws_not_listening() {
    // Bind and immediately drop to reserve a closed localhost port deterministically.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_port = listener.local_addr().unwrap().port();
    drop(listener);

    let venue = IbkrVenue::from_config(
        IbkrConfig {
            host: "127.0.0.1".to_string(),
            port: Some(closed_port),
            client_id: 42,
        },
        true,
    );
    let err = venue.positions().await.unwrap_err();
    assert!(matches!(err, VenueError::Disconnected(_)));
}

#[test]
fn broker_payload_response_parsing_and_secret_redaction() {
    let secret_marker = "TOP-SECRET-NEVER-LEAK-987654";

    // Alpaca
    let alpaca_creds = AlpacaCredentials {
        api_key: Secret::new(secret_marker),
        api_secret: Secret::new(secret_marker),
    };
    let alpaca_venue = AlpacaVenue::new(alpaca_creds.clone(), true).unwrap();
    assert!(alpaca_venue.is_paper());
    assert_eq!(alpaca_venue.base_url(), alpaca::PAPER_BASE_URL);
    assert!(!format!("{alpaca_creds:?}").contains(secret_marker));
    assert!(!format!("{alpaca_venue:?}").contains(secret_marker));
    let alpaca_body =
        alpaca::build_submit_body(&sample_limit_intent("NASDAQ", "AAPL", "a1")).unwrap();
    assert_eq!(alpaca_body["symbol"], "AAPL");
    assert_eq!(alpaca_body["type"], "limit");
    assert_eq!(alpaca_body["limit_price"], "123.45");
    let evt = alpaca::parse_order_response(
        r#"{"id":"alp-1","client_order_id":"a1","status":"accepted"}"#,
        "a1",
    )
    .unwrap();
    assert_eq!(
        evt,
        ExecutionEvent::Accepted {
            client_order_id: "a1".into(),
            venue_order_id: "alp-1".into(),
        }
    );
    let pos = alpaca::parse_positions_response(
        r#"[{"symbol":"NVDA","qty":"5","side":"long","avg_entry_price":"120.50"}]"#,
    )
    .unwrap();
    assert_eq!(pos.len(), 1);
    assert_eq!(pos[0].lots[0].qty.as_decimal(), dec!(5));
    let bal =
        alpaca::parse_account_balances_response(r#"{"cash":"25000.75","currency":"USD"}"#).unwrap();
    assert_eq!(bal[0].amount, dec!(25000.75));
    assert_eq!(bal[0].currency, Currency::USD);

    // Zerodha
    let z_creds = ZerodhaCredentials {
        api_key: Secret::new(secret_marker),
        access_token: Secret::new(secret_marker),
        api_secret: Secret::new(secret_marker),
    };
    let z_venue = ZerodhaVenue::new(z_creds.clone()).unwrap();
    assert!(!format!("{z_creds:?}").contains(secret_marker));
    assert!(!format!("{z_venue:?}").contains(secret_marker));
    let z_form = zerodha::build_submit_form(&sample_limit_intent("NSE", "RELIANCE", "z1")).unwrap();
    assert!(
        z_form
            .iter()
            .any(|(k, v)| k == "order_type" && v == "LIMIT")
    );
    assert!(matches!(
        zerodha::parse_order_response(r#"{"status":"success","data":{"order_id":"230101"}}"#, "z1").unwrap(),
        ExecutionEvent::Accepted { venue_order_id, .. } if venue_order_id == "230101"
    ));
    let z_pos = zerodha::parse_positions_response(
        r#"{"status":"success","data":{"net":[{"exchange":"NSE","tradingsymbol":"INFY","quantity":10,"average_price":1500.25}]}}"#,
    )
    .unwrap();
    assert_eq!(z_pos.len(), 1);
    let z_bal = zerodha::parse_margins_response(
        r#"{"status":"success","data":{"equity":{"available":{"live_balance":50000.50}}}}"#,
    )
    .unwrap();
    assert_eq!(z_bal[0].amount, dec!(50000.50));
    assert_eq!(z_bal[0].currency, Currency::INR);

    // Angel One
    let a_creds = AngelCredentials {
        api_key: Secret::new(secret_marker),
        jwt_token: Secret::new(secret_marker),
        client_local_ip: "127.0.0.1".into(),
        client_public_ip: "127.0.0.1".into(),
        mac_address: "00:00:00:00:00:00".into(),
    };
    let a_venue = AngelVenue::new(a_creds.clone()).unwrap();
    assert!(!format!("{a_creds:?}").contains(secret_marker));
    assert!(!format!("{a_venue:?}").contains(secret_marker));
    let a_body = angel::build_submit_body(&sample_limit_intent("NSE", "SBIN", "ang1")).unwrap();
    assert_eq!(a_body["ordertype"], "LIMIT");
    assert!(matches!(
        angel::parse_order_response(r#"{"status":true,"data":{"orderid":"ANG99"}}"#, "ang1").unwrap(),
        ExecutionEvent::Accepted { venue_order_id, .. } if venue_order_id == "ANG99"
    ));
    assert_eq!(
        angel::parse_rms_balances_response(
            r#"{"status":true,"data":{"availablecash":"12000.25"}}"#
        )
        .unwrap()[0]
            .amount,
        dec!(12000.25)
    );

    // Upstox
    let u_creds = UpstoxCredentials {
        access_token: Secret::new(secret_marker),
    };
    let u_venue = UpstoxVenue::new(u_creds.clone()).unwrap();
    assert!(!format!("{u_creds:?}").contains(secret_marker));
    assert!(!format!("{u_venue:?}").contains(secret_marker));
    let u_body = upstox::build_submit_body(&sample_limit_intent("NSE", "TCS", "u1")).unwrap();
    assert_eq!(u_body["order_type"], "LIMIT");
    assert!(matches!(
        upstox::parse_order_response(r#"{"status":"success","data":{"order_id":"UP123"}}"#, "u1").unwrap(),
        ExecutionEvent::Accepted { venue_order_id, .. } if venue_order_id == "UP123"
    ));
    assert_eq!(
        upstox::parse_funds_response(
            r#"{"status":"success","data":{"equity":{"available_margin":8800.10}}}"#
        )
        .unwrap()[0]
            .amount,
        dec!(8800.10)
    );

    // Dhan
    let d_creds = DhanCredentials {
        client_id: Secret::new(secret_marker),
        access_token: Secret::new(secret_marker),
    };
    let d_venue = DhanVenue::new(d_creds.clone()).unwrap();
    assert!(!format!("{d_creds:?}").contains(secret_marker));
    assert!(!format!("{d_venue:?}").contains(secret_marker));
    let d_body = dhan::build_submit_body("cid", &sample_limit_intent("NSE", "HDFC", "d1")).unwrap();
    assert_eq!(d_body["orderType"], "LIMIT");
    assert!(matches!(
        dhan::parse_order_response(r#"{"orderId":"DH45","orderStatus":"TRANSIT"}"#, "d1").unwrap(),
        ExecutionEvent::Accepted { venue_order_id, .. } if venue_order_id == "DH45"
    ));
    assert_eq!(
        dhan::parse_fundlimit_response(r#"{"availabelBalance":42000.00}"#).unwrap()[0].amount,
        dec!(42000.00)
    );

    // Fyers
    let f_creds = FyersCredentials {
        app_id: Secret::new(secret_marker),
        access_token: Secret::new(secret_marker),
    };
    let f_venue = FyersVenue::new(f_creds.clone()).unwrap();
    assert!(!format!("{f_creds:?}").contains(secret_marker));
    assert!(!format!("{f_venue:?}").contains(secret_marker));
    let f_body = fyers::build_submit_body(&sample_limit_intent("NSE", "INFY", "f1")).unwrap();
    assert_eq!(f_body["type"], 1);
    assert_eq!(f_body["side"], 1);
    assert!(matches!(
        fyers::parse_order_response(r#"{"s":"ok","id":"FY77"}"#, "f1").unwrap(),
        ExecutionEvent::Accepted { venue_order_id, .. } if venue_order_id == "FY77"
    ));
    let f_bal = fyers::parse_funds_response(
        r#"{"s":"ok","fund_limit":[{"title":"Total Balance","equityAmount":10000},{"title":"Available Balance","equityAmount":9500.5}]}"#,
    )
    .unwrap();
    assert_eq!(f_bal[0].amount, dec!(9500.5));
}

#[test]
fn venue_catalog_has_all_10_and_open_execution_venue_requires_keyring_auth() {
    let catalog = build_venue_catalog();
    let ids: Vec<&str> = catalog.iter().map(|v| v.id).collect();
    assert_eq!(
        ids,
        vec![
            "keyless_quotes",
            "binance",
            "coinbase",
            "alpaca",
            "ibkr",
            "zerodha",
            "angel",
            "upstox",
            "dhan",
            "fyers",
        ]
    );

    let kr = MemoryKeyring::new();
    for id in [
        "alpaca", "ibkr", "zerodha", "angel", "upstox", "dhan", "fyers",
    ] {
        let err = open_execution_venue(id, &kr, true)
            .err()
            .unwrap_or_else(|| panic!("expected AuthMissing({id}), got Ok"));
        assert!(
            matches!(err, VenueError::AuthMissing(ref v) if v == id),
            "expected AuthMissing({id}), got {err:?}"
        );
    }

    assert!(matches!(
        open_execution_venue("unknown_broker", &kr, true),
        Err(VenueError::Unsupported(_))
    ));

    // Store valid Alpaca JSON and confirm live/paper routing works.
    kr.set(
        &venue_account_key("alpaca"),
        r#"{"api_key":"AKIA_TEST_KEY","api_secret":"SECRET_TEST_VAL"}"#,
    )
    .unwrap();
    let venue = open_execution_venue("alpaca", &kr, true).unwrap();
    assert_eq!(venue.id(), "alpaca");
}
