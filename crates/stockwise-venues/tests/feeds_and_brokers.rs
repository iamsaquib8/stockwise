//! 100% offline deterministic unit tests for feeds, router, reconnect policy, and brokers.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::time::Duration;
use stockwise_types::{
    Currency, ExecutionEvent, InstrumentId, Lot, OrderIntent, OrderType, Position, Price, Qty,
    Side, TimeInForce,
};
use stockwise_venues::brokers::{alpaca, angel, dhan, fyers, ibkr, upstox, zerodha};
use stockwise_venues::feeds::{binance, coinbase, yahoo};
use stockwise_venues::instruments::{Exchange, Listing};
use stockwise_venues::{
    AlpacaCredentials, AlpacaVenue, AngelCredentials, AngelVenue, DhanCredentials, DhanVenue,
    ExecutionVenue, FyersCredentials, FyersVenue, IbkrConfig, IbkrVenue, KeylessRouter, MarketFeed,
    MemoryKeyring, ReconnectPolicy, Secret, SecretBackend, UpstoxCredentials, UpstoxVenue,
    VenueError, ZerodhaCredentials, ZerodhaVenue, build_venue_catalog, ensure_bookable,
    ensure_supported, kite_checksum, open_execution_venue, quote_currency_known, route_venue,
    venue_account_key,
};

fn listing() -> Listing {
    Listing {
        exchange: Exchange::Nse,
        ticker: "SBIN".into(),
        trading_symbol: "SBIN-EQ".into(),
        id: "3045".into(),
        code: "3045".into(),
    }
}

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
    let bnb_dash: InstrumentId = "AUTO:BNB-USD".parse().unwrap();
    let f_dash: InstrumentId = "AUTO:F-USD".parse().unwrap();
    let btc_busd: InstrumentId = "BINANCE:BTCBUSD".parse().unwrap();
    let eth_fdusd: InstrumentId = "BINANCE:ETHFDUSD".parse().unwrap();
    assert_eq!(binance::normalize_symbol(&btc_dash), "BTCUSDT");
    assert_eq!(binance::normalize_symbol(&btc_usdt), "BTCUSDT");
    assert_eq!(binance::normalize_symbol(&eth_usdc), "ETHUSDC");
    assert_eq!(binance::normalize_symbol(&sol_slash), "SOLUSDT");
    assert_eq!(binance::normalize_symbol(&bnb_dash), "BNBUSDT");
    assert_eq!(binance::normalize_symbol(&f_dash), "FUSDT");
    assert_eq!(binance::normalize_symbol(&btc_busd), "BTCBUSD");
    assert_eq!(binance::normalize_symbol(&eth_fdusd), "ETHFDUSD");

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
    assert_eq!(book.bids.len(), 2);
    assert_eq!(book.asks.len(), 2);
    assert!(book.validate_not_crossed().is_ok());

    let trimmed =
        binance::parse_book_json_with_depth(depth_json, &btc_usdt, 2_000, Some(1)).unwrap();
    assert_eq!(trimmed.bids.len(), 1);
    assert_eq!(trimmed.asks.len(), 1);
    assert_eq!(
        trimmed.best_bid().unwrap().as_decimal(),
        dec!(64120.12345678)
    );
    assert_eq!(
        trimmed.best_ask().unwrap().as_decimal(),
        dec!(64121.87654321)
    );

    let empty = binance::parse_book_json_with_depth(depth_json, &btc_usdt, 2_000, Some(0)).unwrap();
    assert!(empty.bids.is_empty());
    assert!(empty.asks.is_empty());

    // Extreme prices near Decimal::MAX must not panic on midpoint calculation.
    let max_d = rust_decimal::Decimal::MAX;
    let max_minus_two = max_d - dec!(2);
    let extreme_quote = format!(
        r#"{{"symbol":"BTCUSDT","bidPrice":"{max_minus_two}","bidQty":"1","askPrice":"{max_d}","askQty":"1"}}"#
    );
    let extreme_tick = binance::parse_quote_json(&extreme_quote, &btc_usdt, 3_000).unwrap();
    assert_eq!(extreme_tick.last.as_decimal(), max_d - dec!(1));

    let identical_max_quote = format!(
        r#"{{"symbol":"BTCUSDT","bidPrice":"{max_d}","bidQty":"1","askPrice":"{max_d}","askQty":"1"}}"#
    );
    let identical_max_tick =
        binance::parse_quote_json(&identical_max_quote, &btc_usdt, 4_000).unwrap();
    assert_eq!(identical_max_tick.last.as_decimal(), max_d);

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

    // When base_delay_ms > max_delay_ms, clamp strictly to max_delay_ms.
    let clamped = ReconnectPolicy::new(5_000, 1_000, Some(3));
    assert_eq!(clamped.delay_for_attempt(0), Duration::from_millis(1_000));
    assert_eq!(clamped.delay_for_attempt(2), Duration::from_millis(1_000));
    assert_eq!(clamped.delay_for_attempt(50), Duration::from_millis(1_000));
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

#[tokio::test]
async fn ibkr_venue_reports_unsupported_when_reachable_without_handshake() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accept_task = tokio::spawn(async move {
        for _ in 0..4 {
            let _ = listener.accept().await;
        }
    });

    let venue = IbkrVenue::from_config(
        IbkrConfig {
            host: "127.0.0.1".to_string(),
            port: Some(port),
            client_id: 7,
        },
        true,
    );
    let intent = sample_limit_intent("NASDAQ", "AAPL", "cid-ib-live");
    assert!(matches!(
        venue.submit(&intent).await.unwrap_err(),
        VenueError::Unsupported(_)
    ));
    assert!(matches!(
        venue.cancel("cid-ib-live").await.unwrap_err(),
        VenueError::Unsupported(_)
    ));
    assert!(matches!(
        venue.positions().await.unwrap_err(),
        VenueError::Unsupported(_)
    ));
    assert!(matches!(
        venue.balances().await.unwrap_err(),
        VenueError::Unsupported(_)
    ));
    accept_task.abort();
}

#[test]
fn broker_payload_response_parsing_and_secret_redaction() {
    let secret_marker = "TOP-SECRET-NEVER-LEAK-987654";

    // Alpaca
    let alpaca_creds = AlpacaCredentials {
        api_key: Secret::new(secret_marker),
        api_secret: Secret::new(secret_marker),
    };
    let alpaca_venue = AlpacaVenue::new(alpaca_creds.clone()).unwrap();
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
    let a_body =
        angel::build_submit_body(&listing(), &sample_limit_intent("NSE", "SBIN", "ang1")).unwrap();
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
    let u_body =
        upstox::build_submit_body(&listing(), &sample_limit_intent("NSE", "TCS", "u1")).unwrap();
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
    let d_body =
        dhan::build_submit_body("cid", &listing(), &sample_limit_intent("NSE", "HDFC", "d1"))
            .unwrap();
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
fn venue_catalog_has_all_11_and_open_execution_venue_requires_keyring_auth() {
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
            "groww",
            "openalgo",
        ]
    );

    let kr = MemoryKeyring::new();
    for id in ["alpaca", "ibkr"] {
        let err = open_execution_venue(id, &kr, true)
            .err()
            .unwrap_or_else(|| panic!("expected AuthMissing({id}), got Ok"));
        assert!(
            matches!(err, VenueError::AuthMissing(ref v) if v == id),
            "expected AuthMissing({id}), got {err:?}"
        );
    }
    for id in [
        "zerodha", "angel", "upstox", "dhan", "fyers", "groww", "openalgo",
    ] {
        let err = open_execution_venue(id, &kr, false)
            .err()
            .unwrap_or_else(|| panic!("expected AuthMissing({id}), got Ok"));
        assert!(
            matches!(err, VenueError::AuthMissing(ref v) if v == id),
            "expected AuthMissing({id}), got {err:?}"
        );
        let paper_err = open_execution_venue(id, &kr, true)
            .err()
            .unwrap_or_else(|| panic!("expected Unsupported({id} paper), got Ok"));
        assert!(
            matches!(paper_err, VenueError::Unsupported(_)),
            "expected Unsupported({id} paper), got {paper_err:?}"
        );
    }

    assert!(matches!(
        open_execution_venue("unknown_broker", &kr, true),
        Err(VenueError::Unsupported(_))
    ));

    // Confirm paper=true is still rejected for live-only venues even with valid credentials.
    kr.set(
        &venue_account_key("zerodha"),
        r#"{"api_key":"K_TEST","access_token":"T_TEST"}"#,
    )
    .unwrap();
    assert!(matches!(
        open_execution_venue("zerodha", &kr, true),
        Err(VenueError::Unsupported(_))
    ));
    assert_eq!(
        open_execution_venue("zerodha", &kr, false).unwrap().id(),
        "zerodha"
    );

    // Alpaca opens as a practice account only.
    kr.set(
        &venue_account_key("alpaca"),
        r#"{"api_key":"PK_TEST_KEY","api_secret":"SECRET_TEST_VAL"}"#,
    )
    .unwrap();
    let venue = open_execution_venue("alpaca", &kr, true).unwrap();
    assert_eq!(venue.id(), "alpaca");
    assert!(matches!(
        open_execution_venue("alpaca", &kr, false),
        Err(VenueError::Unsupported(why)) if why.contains("real money")
    ));
}

fn sample_intent_with_tif(
    venue: &str,
    symbol: &str,
    client_id: &str,
    tif: TimeInForce,
) -> OrderIntent {
    OrderIntent::Submit {
        client_order_id: client_id.to_string(),
        instrument: InstrumentId::try_new(venue, symbol).unwrap(),
        side: Side::Buy,
        qty: Qty::new(dec!(2)),
        order_type: OrderType::StopLimit {
            trigger: Price::try_new(dec!(120.50)).unwrap(),
            limit: Price::try_new(dec!(123.45)).unwrap(),
        },
        tif,
    }
}

#[test]
fn alpaca_filled_order_and_incomplete_position_validation() {
    let filled_json = r#"{
        "id": "alp-fill-1",
        "client_order_id": "a-fill-1",
        "status": "filled",
        "symbol": "AAPL",
        "side": "buy",
        "filled_qty": "2",
        "filled_avg_price": "123.45",
        "filled_at": "2026-01-01T15:30:00Z"
    }"#;
    let evt = alpaca::parse_order_response(filled_json, "fallback").unwrap();
    match evt {
        ExecutionEvent::Filled(fill) => {
            assert_eq!(fill.client_order_id, "a-fill-1");
            assert_eq!(fill.venue_order_id, "alp-fill-1");
            assert_eq!(fill.instrument.to_string(), "ALPACA:AAPL");
            assert_eq!(fill.side, Side::Buy);
            assert_eq!(fill.fill_qty.as_decimal(), dec!(2));
            assert_eq!(fill.fill_price.as_decimal(), dec!(123.45));
            assert!(fill.ts_ns > 0);
        }
        other => panic!("expected ExecutionEvent::Filled, got {other:?}"),
    }

    // status == "filled" with zero filled_qty falls back to Accepted.
    let zero_fill_json = r#"{
        "id": "alp-zero-1",
        "client_order_id": "a-zero-1",
        "status": "filled",
        "filled_qty": "0",
        "filled_avg_price": null
    }"#;
    assert!(matches!(
        alpaca::parse_order_response(zero_fill_json, "fallback").unwrap(),
        ExecutionEvent::Accepted { venue_order_id, .. } if venue_order_id == "alp-zero-1"
    ));

    // Incomplete nonzero positions must be rejected instead of returning empty flat positions.
    assert!(matches!(
        alpaca::parse_positions_response(r#"[{"symbol":"NVDA","qty":"5","side":"long"}]"#),
        Err(VenueError::Parse(_))
    ));
    assert!(matches!(
        alpaca::parse_positions_response(
            r#"[{"symbol":"NVDA","qty":"5","side":"long","avg_entry_price":null}]"#
        ),
        Err(VenueError::Parse(_))
    ));
    assert!(matches!(
        alpaca::parse_positions_response(
            r#"[{"symbol":"NVDA","side":"long","avg_entry_price":"120.00"}]"#
        ),
        Err(VenueError::Parse(_))
    ));
}

#[test]
fn indian_brokers_reject_unsupported_exchange_and_tif_and_validate_cancel() {
    // Zerodha exchange rejection
    assert!(matches!(
        zerodha::build_submit_form(&sample_limit_intent("NYSE", "INFY", "z-bad-ex")),
        Err(VenueError::Unsupported(_))
    ));

    // Reject unsupported TimeInForce (Gtc, Fok) across all 5 Indian brokers.
    for tif in [TimeInForce::Gtc, TimeInForce::Fok] {
        let intent = sample_intent_with_tif("NSE", "INFY", "cid-tif", tif);
        assert!(matches!(
            zerodha::build_submit_form(&intent),
            Err(VenueError::Unsupported(_))
        ));
        assert!(matches!(
            angel::build_submit_body(&listing(), &intent),
            Err(VenueError::Unsupported(_))
        ));
        assert!(matches!(
            dhan::build_submit_body("cid", &listing(), &intent),
            Err(VenueError::Unsupported(_))
        ));
        assert!(matches!(
            fyers::build_submit_body(&intent),
            Err(VenueError::Unsupported(_))
        ));
        assert!(matches!(
            upstox::build_submit_body(&listing(), &intent),
            Err(VenueError::Unsupported(_))
        ));
    }

    // Angel One positions status:false must return Rejected.
    assert!(matches!(
        angel::parse_positions_response(r#"{"status":false,"message":"invalid token","data":null}"#),
        Err(VenueError::Rejected { venue, reason }) if venue == "angel" && reason == "invalid token"
    ));

    // Cancel response validation across all 5 Indian brokers.
    assert_eq!(
        zerodha::parse_cancel_response(r#"{"status":"success","data":{"order_id":"1"}}"#, "z1")
            .unwrap(),
        ExecutionEvent::Cancelled {
            client_order_id: "z1".into()
        }
    );
    assert!(matches!(
        zerodha::parse_cancel_response(r#"{"status":"error","message":"already filled"}"#, "z1"),
        Err(VenueError::Rejected { venue, .. }) if venue == "zerodha"
    ));
    assert!(matches!(
        zerodha::parse_cancel_response(r#"{}"#, "z1"),
        Err(VenueError::Parse(_))
    ));

    assert_eq!(
        angel::parse_cancel_response(r#"{"status":true,"data":{"orderid":"a1"}}"#, "a1").unwrap(),
        ExecutionEvent::Cancelled {
            client_order_id: "a1".into()
        }
    );
    assert!(matches!(
        angel::parse_cancel_response(r#"{"status":false,"message":"cannot cancel"}"#, "a1"),
        Err(VenueError::Rejected { venue, .. }) if venue == "angel"
    ));
    assert!(matches!(
        angel::parse_cancel_response(r#"{"data":{}}"#, "a1"),
        Err(VenueError::Parse(_))
    ));

    assert_eq!(
        dhan::parse_cancel_response(r#"{"orderId":"d1","orderStatus":"CANCELLED"}"#, "d1").unwrap(),
        ExecutionEvent::Cancelled {
            client_order_id: "d1".into()
        }
    );
    assert!(matches!(
        dhan::parse_cancel_response(
            r#"{"orderId":"d1","orderStatus":"REJECTED","omsErrorDescription":"closed"}"#,
            "d1"
        ),
        Err(VenueError::Rejected { venue, .. }) if venue == "dhan"
    ));
    assert!(matches!(
        dhan::parse_cancel_response(r#"{"orderId":"d1","orderStatus":"PENDING"}"#, "d1"),
        Err(VenueError::Rejected { venue, .. }) if venue == "dhan"
    ));

    assert_eq!(
        fyers::parse_cancel_response(r#"{"s":"ok","id":"f1"}"#, "f1").unwrap(),
        ExecutionEvent::Cancelled {
            client_order_id: "f1".into()
        }
    );
    assert!(matches!(
        fyers::parse_cancel_response(r#"{"s":"error","message":"order not found"}"#, "f1"),
        Err(VenueError::Rejected { venue, .. }) if venue == "fyers"
    ));
    assert!(matches!(
        fyers::parse_cancel_response(r#"{"id":"f1"}"#, "f1"),
        Err(VenueError::Parse(_))
    ));

    assert_eq!(
        upstox::parse_cancel_response(r#"{"status":"success","data":{"order_id":"u1"}}"#, "u1")
            .unwrap(),
        ExecutionEvent::Cancelled {
            client_order_id: "u1".into()
        }
    );
    assert!(matches!(
        upstox::parse_cancel_response(
            r#"{"status":"error","errors":[{"message":"cancel denied"}]}"#,
            "u1"
        ),
        Err(VenueError::Rejected { venue, .. }) if venue == "upstox"
    ));
    assert!(matches!(
        upstox::parse_cancel_response(r#"{"data":{}}"#, "u1"),
        Err(VenueError::Parse(_))
    ));
}

#[test]
fn upstox_numeric_payload_and_position_multiplier_and_price_fallback() {
    let intent = sample_intent_with_tif("NSE", "TCS", "u-num-1", TimeInForce::Day);
    let body = upstox::build_submit_body(&listing(), &intent).unwrap();
    assert_eq!(body["quantity"].as_i64(), Some(2));
    assert!(body["price"].is_number());
    assert!(body["trigger_price"].is_number());
    assert_eq!(body["price"].to_string(), "123.45");
    assert_eq!(body["trigger_price"].to_string(), "120.5");

    // Fractional quantity must be rejected for Upstox.
    let frac_intent = OrderIntent::Submit {
        client_order_id: "u-frac".to_string(),
        instrument: InstrumentId::try_new("NSE", "TCS").unwrap(),
        side: Side::Buy,
        qty: Qty::new(dec!(1.5)),
        order_type: OrderType::Market,
        tif: TimeInForce::Day,
    };
    assert!(matches!(
        upstox::build_submit_body(&listing(), &frac_intent),
        Err(VenueError::Rejected { venue, .. }) if venue == "upstox"
    ));

    let positions_json = r#"{
        "status": "success",
        "data": [
            {
                "exchange": "NFO",
                "tradingsymbol": "NIFTY26DECFUT",
                "quantity": 50,
                "multiplier": 25,
                "average_price": null,
                "buy_price": 24100.5,
                "sell_price": 0
            },
            {
                "exchange": "NSE",
                "tradingsymbol": "INFY",
                "quantity": -10,
                "multiplier": 1,
                "average_price": null,
                "buy_price": 0,
                "sell_price": 1525.25
            }
        ]
    }"#;
    let positions = upstox::parse_positions_response(positions_json).unwrap();
    assert_eq!(positions.len(), 2);
    assert_eq!(positions[0].multiplier, dec!(25));
    assert_eq!(positions[0].lots[0].unit_cost.as_decimal(), dec!(24100.5));
    assert_eq!(positions[1].multiplier, dec!(1));
    assert_eq!(positions[1].lots[0].qty.as_decimal(), dec!(-10));
    assert_eq!(positions[1].lots[0].unit_cost.as_decimal(), dec!(1525.25));

    // Nonzero quantity with no valid positive basis must error rather than emit an empty-lot position.
    let missing_basis_json = r#"{
        "status": "success",
        "data": [
            {
                "exchange": "BSE",
                "tradingsymbol": "FCONSUMER",
                "quantity": 1,
                "multiplier": 1,
                "average_price": null,
                "buy_price": 0,
                "sell_price": 0
            }
        ]
    }"#;
    assert!(matches!(
        upstox::parse_positions_response(missing_basis_json),
        Err(VenueError::Parse(msg)) if msg.contains("FCONSUMER")
    ));
}

#[tokio::test]
async fn build_http_client_does_not_follow_cross_origin_redirects_with_broker_headers() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let second_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let second_addr = second_listener.local_addr().unwrap();
    let second_hit = Arc::new(AtomicBool::new(false));
    let second_hit_clone = Arc::clone(&second_hit);

    let second_task = tokio::spawn(async move {
        if let Ok((mut sock, _)) = second_listener.accept().await {
            second_hit_clone.store(true, Ordering::SeqCst);
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await;
        }
    });

    let first_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let first_addr = first_listener.local_addr().unwrap();
    let location = format!("http://{second_addr}/steal");

    let first_task = tokio::spawn(async move {
        let (mut sock, _) = first_listener.accept().await.unwrap();
        let mut buf = [0u8; 2048];
        let _ = sock.read(&mut buf).await;
        let resp = format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        sock.write_all(resp.as_bytes()).await.unwrap();
    });

    let client = stockwise_venues::http::build_http_client(5).unwrap();
    let resp = client
        .get(format!("http://{first_addr}/v2/positions"))
        .header("APCA-API-SECRET-KEY", "secret-alpaca")
        .header("X-PrivateKey", "secret-angel")
        .header("access-token", "secret-dhan")
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), reqwest::StatusCode::FOUND);
    first_task.await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        !second_hit.load(Ordering::SeqCst),
        "redirect target must never receive broker credential headers"
    );
    second_task.abort();
}

#[test]
fn all_indian_brokers_reject_fractional_quantities_and_yahoo_normalizes_indices() {
    let frac = OrderIntent::Submit {
        client_order_id: "in-frac".to_string(),
        instrument: InstrumentId::try_new("NSE", "RELIANCE").unwrap(),
        side: Side::Buy,
        qty: Qty::new(dec!(1.5)),
        order_type: OrderType::Market,
        tif: TimeInForce::Day,
    };
    assert!(matches!(
        zerodha::build_submit_form(&frac),
        Err(VenueError::Rejected { venue, .. }) if venue == "zerodha"
    ));
    assert!(matches!(
        angel::build_submit_body(&listing(), &frac),
        Err(VenueError::Rejected { venue, .. }) if venue == "angel"
    ));
    assert!(matches!(
        dhan::build_submit_body("cid", &listing(), &frac),
        Err(VenueError::Rejected { venue, .. }) if venue == "dhan"
    ));
    assert!(matches!(
        fyers::build_submit_body(&frac),
        Err(VenueError::Rejected { venue, .. }) if venue == "fyers"
    ));
    assert!(matches!(
        upstox::build_submit_body(&listing(), &frac),
        Err(VenueError::Rejected { venue, .. }) if venue == "upstox"
    ));

    assert_eq!(
        yahoo::normalize_symbol(&InstrumentId::try_new("NSE", "M&M").unwrap()),
        "M&M.NS"
    );
    assert_eq!(
        yahoo::normalize_symbol(&InstrumentId::try_new("NSE", "^NSEI").unwrap()),
        "^NSEI"
    );
    assert_eq!(
        yahoo::normalize_symbol(&"^BSESN".parse().unwrap()),
        "^BSESN"
    );
}

#[test]
fn crypto_pairs_are_never_booked_in_another_pairs_currency() {
    for (raw, wrong) in [
        ("COINBASE:BTC-GBP", Currency::USD),
        ("COINBASE:BTCEUR", Currency::USD),
        ("BTC-EUR", Currency::USD),
        ("ETH-BTC", Currency::USD),
        ("BINANCE:ETHBTC", Currency::USDT),
        ("BINANCE:BTC-EUR", Currency::USDT),
    ] {
        let id: InstrumentId = raw.parse().unwrap();
        assert!(
            !quote_currency_known(&id) || id.infer_currency(Currency::USD) != wrong,
            "{raw} would be booked in {}",
            wrong.code()
        );
    }
    for (raw, want) in [
        ("BINANCE:BNB-USD", Currency::USDT),
        ("BINANCE:BTCUSDT", Currency::USDT),
        ("COINBASE:BTCUSD", Currency::USD),
        ("COINBASE:ETH-USDT", Currency::USDT),
        ("ETH-USD", Currency::USD),
        ("BRK-B", Currency::USD),
        ("BAC-PL", Currency::USD),
        ("NSE:BAJAJ-AUTO", Currency::INR),
        ("BAJAJ-AUTO.NS", Currency::INR),
    ] {
        let id: InstrumentId = raw.parse().unwrap();
        assert!(quote_currency_known(&id), "{raw}");
        assert_eq!(id.infer_currency(Currency::USD), want, "{raw}");
    }
}

#[tokio::test]
async fn router_refuses_unknown_exchange_prefixes_before_any_request() {
    let dead = "http://127.0.0.1:1";
    let router = KeylessRouter::from_feeds(
        binance::BinanceFeed::with_base_url(dead).unwrap(),
        coinbase::CoinbaseFeed::with_base_url(dead).unwrap(),
        yahoo::YahooFeed::with_base_url(dead).unwrap(),
    );
    for raw in ["KRAKEN:BTC-USD", "TSE:7203", "CME:ESZ6", "LONN:VWRL"] {
        let id: InstrumentId = raw.parse().unwrap();
        for err in [
            router.fetch_quote(&id).await.unwrap_err(),
            router.fetch_bars(&id, "1d", 5).await.unwrap_err(),
            router.fetch_book(&id, 5).await.unwrap_err(),
        ] {
            assert!(
                matches!(&err, VenueError::Unsupported(m) if m.contains("unknown exchange prefix")),
                "{raw}: {err}"
            );
        }
    }
    for raw in [
        "AAPL",
        "NSE:INFY",
        "NYSE:IBM",
        "ALPACA:BTC-USD",
        "ZERODHA:TCS",
        "LON:VOD",
    ] {
        assert!(ensure_supported(&raw.parse().unwrap()).is_ok(), "{raw}");
    }
    assert_eq!(route_venue(&"ALPACA:BTC-USD".parse().unwrap()), "coinbase");
    assert_eq!(route_venue(&"LON:X-USD".parse().unwrap()), "yahoo");
}

#[test]
fn exchange_prefixes_become_yahoo_suffixes() {
    for (raw, want) in [
        ("LON:VWRL", "VWRL.L"),
        ("LSE:BP.", "BP.L"),
        ("LON:VOD.L", "VOD.L"),
        ("XETRA:SAP", "SAP.DE"),
        ("TSX:RCI.B", "RCI-B.TO"),
        ("ASX:BHP", "BHP.AX"),
        ("HKEX:5", "0005.HK"),
        ("HKEX:00700", "0700.HK"),
        ("HKEX:80700", "80700.HK"),
        ("TYO:7203", "7203.T"),
        ("NSE_EQ:TCS", "TCS.NS"),
        ("NSE:INFY", "INFY.NS"),
        ("BSE:TCS", "TCS.BO"),
        ("NYSE:BRK.B", "BRK.B"),
        ("ALPACA:AAPL", "AAPL"),
        ("XETR:SAP", "SAP.DE"),
        ("ETR:SAP", "SAP.DE"),
        ("FRA:SAP", "SAP.F"),
        ("EPA:MC", "MC.PA"),
        ("AMS:ASML", "ASML.AS"),
        ("EBR:KBC", "KBC.BR"),
        ("BIT:ENI", "ENI.MI"),
        ("BME:SAN", "SAN.MC"),
        ("SWX:NESN", "NESN.SW"),
        ("STO:VOLV.B", "VOLV-B.ST"),
        ("CPH:MAERSK.B", "MAERSK-B.CO"),
        ("HEL:NOKIA", "NOKIA.HE"),
        ("OSL:EQNR", "EQNR.OL"),
        ("TSXV:ABC", "ABC.V"),
        ("CVE:ABC", "ABC.V"),
        ("NZE:AIR", "AIR.NZ"),
        ("HKG:5", "0005.HK"),
        ("SEHK:9988", "9988.HK"),
        ("SGX:D05", "D05.SI"),
        ("SHA:600519", "600519.SS"),
        ("SHE:000001", "000001.SZ"),
        ("BVMF:PETR4", "PETR4.SA"),
        ("BMV:WALMEX", "WALMEX.MX"),
        ("BSE_EQ:TCS", "TCS.BO"),
    ] {
        let id: InstrumentId = raw.parse().unwrap();
        assert_eq!(yahoo::normalize_symbol(&id), want, "{raw}");
    }
}

#[test]
fn quote_currency_is_known_only_when_the_symbol_settles_it() {
    let id = |raw: &str| raw.parse::<InstrumentId>().unwrap();
    for raw in [
        "AAPL",
        "BRK.B",
        "NASDAQ:BF.B",
        "NSE:INFY",
        "INFY.NS",
        "BSE:TCS",
        "^NSEI",
        "BINANCE:BTCUSDT",
        "BTC-USD",
        "ALPACA:AAPL",
        "BRK.B",
        "NYSE:BF.B",
        "NSE_EQ:TCS",
        "HKEX:700",
        "0700.HK",
        "XETRA:SAP",
        "SAP.DE",
        "TSX:RCI.B",
        "005930.KS",
        "2330.TW",
        "BTC-EUR",
        "BINANCE:ETHBTC",
    ] {
        assert!(quote_currency_known(&id(raw)), "{raw}");
    }
    for raw in [
        "LON:VWRL",
        "VWRL.L",
        "NSE:VWRL.L",
        "EURUSD=X",
        "GC=F",
        "^FTSE",
        "KRAKEN:AAPL",
    ] {
        assert!(!quote_currency_known(&id(raw)), "{raw}");
    }
}

#[test]
fn unknown_currency_can_only_be_closed() {
    let id: InstrumentId = "VWRL.L".parse().unwrap();
    let qty = |n| Qty::new(n);
    let held = [Position {
        instrument: id.clone(),
        currency: Currency::USD,
        multiplier: dec!(1),
        lots: vec![Lot {
            qty: qty(dec!(2)),
            unit_cost: Price::try_new(dec!(100)).unwrap(),
            fee: dec!(0),
            opened_ts_ns: 0,
        }],
        realized_pnl: dec!(0),
    }];
    assert!(ensure_bookable(&id, Side::Sell, qty(dec!(2)), &held).is_ok());
    for (side, n, positions) in [
        (Side::Sell, dec!(3), &held[..]),
        (Side::Buy, dec!(1), &held[..]),
        (Side::Sell, dec!(1), &[][..]),
    ] {
        assert!(ensure_bookable(&id, side, qty(n), positions).is_err());
    }
}

#[test]
fn a_holding_in_the_wrong_currency_can_be_closed_but_not_added_to() {
    let id: InstrumentId = "SAP.DE".parse().unwrap();
    let mut held = Position::new(id.clone(), Currency::USD, dec!(1));
    let buy =
        |positions: &[Position]| ensure_bookable(&id, Side::Buy, Qty::new(dec!(1)), positions);
    assert!(buy(std::slice::from_ref(&held)).is_ok());
    held.lots.push(Lot {
        qty: Qty::new(dec!(2)),
        unit_cost: Price::try_new(dec!(100)).unwrap(),
        fee: dec!(0),
        opened_ts_ns: 0,
    });
    let held = [held];
    assert!(ensure_bookable(&id, Side::Sell, Qty::new(dec!(2)), &held).is_ok());
    let err = buy(&held).unwrap_err().to_string();
    assert!(err.contains("held in USD") && err.contains("EUR"), "{err}");
}

#[test]
fn a_broker_name_without_an_exchange_can_only_be_closed() {
    let id = |raw: &str| raw.parse::<InstrumentId>().unwrap();
    let one = Qty::new(dec!(1));
    for broker in ["IBKR", "ZERODHA", "ANGEL", "UPSTOX", "DHAN", "FYERS"] {
        let bare = id(&format!("{broker}:INFY"));
        for side in [Side::Buy, Side::Sell] {
            let err = ensure_bookable(&bare, side, one, &[])
                .unwrap_err()
                .to_string();
            assert!(err.contains("AAPL") && err.contains("INFY.NS"), "{err}");
        }
        // Quotes do not change, and a full ticker or another prefix settles the exchange.
        assert!(ensure_supported(&bare).is_ok());
        let full = id(&format!("{broker}:INFY.NS"));
        assert!(ensure_bookable(&full, Side::Buy, one, &[]).is_ok());

        let mut held = Position::new(bare.clone(), Currency::USD, dec!(1));
        held.apply_fill(&stockwise_types::Fill {
            client_order_id: "old".into(),
            venue_order_id: "old".into(),
            instrument: bare.clone(),
            side: Side::Buy,
            fill_price: Price::try_new(dec!(10)).unwrap(),
            fill_qty: Qty::new(dec!(2)),
            fee: stockwise_types::Money::zero(Currency::USD),
            ts_ns: 0,
        })
        .unwrap();
        let held = [held];
        assert!(ensure_bookable(&bare, Side::Sell, Qty::new(dec!(2)), &held).is_ok());
        assert!(ensure_bookable(&bare, Side::Sell, Qty::new(dec!(3)), &held).is_err());
        assert!(ensure_bookable(&bare, Side::Buy, one, &held).is_err());
    }
    assert!(ensure_bookable(&id("ALPACA:AAPL"), Side::Buy, one, &[]).is_ok());
}

#[test]
fn a_coin_pair_is_not_booked_under_a_stock_exchange_or_broker() {
    let id = |raw: &str| raw.parse::<InstrumentId>().unwrap();
    let one = Qty::new(dec!(1));
    for (raw, instead) in [
        ("NASDAQ:BTC-USD", "write BTC-USD, COINBASE:BTC-USD"),
        ("NYSE:BTC-EUR", "write BTC-EUR"),
        ("ALPACA:BTC-USD", "write BTC-USD"),
        ("IBKR:BTCUSDT", "write BINANCE:BTCUSDT"),
    ] {
        let err = ensure_bookable(&id(raw), Side::Buy, one, &[]).unwrap_err();
        assert!(err.to_string().contains(instead), "{err}");
        let mut held = Position::new(id(raw), Currency::USD, Decimal::ONE);
        held.lots.push(Lot {
            qty: one,
            unit_cost: Price::try_new(dec!(5)).unwrap(),
            fee: Decimal::ZERO,
            opened_ts_ns: 0,
        });
        assert!(ensure_bookable(&id(raw), Side::Sell, one, &[held]).is_ok());
    }
    for raw in [
        "BTC-USD",
        "YAHOO:BTC-USD",
        "COINBASE:BTC-USD",
        "BINANCE:BTCUSDT",
    ] {
        assert!(
            ensure_bookable(&id(raw), Side::Buy, one, &[]).is_ok(),
            "{raw}"
        );
    }
}
