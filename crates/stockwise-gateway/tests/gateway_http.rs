//! End-to-end offline HTTP integration tests for `stockwise-gateway` (`/api/v1/*` and `/api/v2/*`).

use rust_decimal_macros::dec;
use serde_json::{Value, json};
use std::sync::Arc;
use stockwise_engine::{PaperBackplane, PriceList};
use stockwise_gateway::{
    ApiKeyScope, AuditLog, AuthManager, GatewayMode, GatewayState, StaticQuoteProvider, SymbolInfo,
    create_key, openalgo_to_instrument, serve,
};
use stockwise_types::{
    Bar, BookLevel, Currency, Money, OrderBookL2, Price, Qty, RiskLimits, SessionState, Tick,
};
use stockwise_venues::MemoryKeyring;
use tokio::net::TcpListener;

struct TestGateway {
    base_url: String,
    paper_key: String,
    read_key: String,
}

async fn start_gateway() -> TestGateway {
    let keyring = MemoryKeyring::new();
    let paper = create_key(
        &keyring,
        "bot-paper",
        ApiKeyScope::Paper,
        Some("dhan_swing".to_string()),
        1000,
    )
    .unwrap();
    let read = create_key(&keyring, "bot-read", ApiKeyScope::Read, None, 1000).unwrap();

    let quotes = Arc::new(StaticQuoteProvider::new());
    let reliance = openalgo_to_instrument("NSE", "RELIANCE").unwrap();
    let tcs = openalgo_to_instrument("NSE", "TCS").unwrap();

    quotes.set_tick(Tick {
        instrument: reliance.clone(),
        ts_ns: 1_735_000_000_000_000_000,
        last: Price::try_new(dec!(2500.00)).unwrap(),
        size: Qty::new(dec!(1200)),
        bid: Some(Price::try_new(dec!(2499.50)).unwrap()),
        ask: Some(Price::try_new(dec!(2500.50)).unwrap()),
        session: SessionState::Regular,
    });
    quotes.set_tick(Tick {
        instrument: tcs.clone(),
        ts_ns: 1_735_000_000_000_000_000,
        last: Price::try_new(dec!(4000.00)).unwrap(),
        size: Qty::new(dec!(500)),
        bid: Some(Price::try_new(dec!(3999.00)).unwrap()),
        ask: Some(Price::try_new(dec!(4001.00)).unwrap()),
        session: SessionState::Regular,
    });
    quotes.set_book(OrderBookL2 {
        instrument: reliance.clone(),
        ts_ns: 1_735_000_000_000_000_000,
        bids: vec![BookLevel {
            price: Price::try_new(dec!(2499.50)).unwrap(),
            qty: Qty::new(dec!(50)),
        }],
        asks: vec![BookLevel {
            price: Price::try_new(dec!(2500.50)).unwrap(),
            qty: Qty::new(dec!(40)),
        }],
    });
    quotes.set_bars(
        reliance.clone(),
        vec![Bar {
            instrument: reliance,
            open_ts_ns: 1_735_000_000_000_000_000,
            close_ts_ns: 1_735_003_600_000_000_000,
            open: Price::try_new(dec!(2480)).unwrap(),
            high: Price::try_new(dec!(2510)).unwrap(),
            low: Price::try_new(dec!(2475)).unwrap(),
            close: Price::try_new(dec!(2500)).unwrap(),
            volume: dec!(10000),
        }],
    );
    quotes.add_symbol(SymbolInfo {
        symbol: "RELIANCE".to_string(),
        exchange: "NSE".to_string(),
        name: "Reliance Industries Ltd".to_string(),
        instrument_type: "EQ".to_string(),
        lot_size: 1,
        tick_size: "0.05".to_string(),
        freeze_qty: 10000,
    });

    let mut backplane = PaperBackplane::open_in_memory().unwrap();
    backplane
        .deposit(Money::new(dec!(1_000_000), Currency::INR))
        .unwrap();

    let state = GatewayState::new(
        GatewayMode::Analyze,
        backplane,
        RiskLimits {
            max_order_notional: dec!(200000),
            max_position_weight_pct: dec!(50),
            max_daily_loss: dec!(50000),
            kill_switch_armed: false,
        },
        PriceList::default(),
        quotes,
        Arc::new(AuditLog::open_in_memory().unwrap()),
        AuthManager::from_backend(&keyring, vec![]).unwrap(),
        Some("zerodha_main".to_string()),
        None,
    );

    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = serve(listener, state).await;
    });

    TestGateway {
        base_url: format!("http://{addr}"),
        paper_key: paper.plaintext,
        read_key: read.plaintext,
    }
}

#[tokio::test]
async fn openalgo_v1_end_to_end_and_safety_invariants() {
    let gw = start_gateway().await;
    let client = reqwest::Client::new();

    // 1. Unauthorized rejected
    let unauth = client
        .post(format!("{}/api/v1/ping", gw.base_url))
        .json(&json!({"apikey": "wrong"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), 401);

    // 2. Ping & Analyzer status
    let ping: Value = client
        .post(format!("{}/api/v1/ping", gw.base_url))
        .json(&json!({"apikey": gw.paper_key}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ping["status"], "success");
    assert_eq!(ping["data"]["broker"], "dhan_swing");
    assert_eq!(ping["data"]["mode"], "analyze");

    // 3. Read-scoped key can read quotes, cannot place orders
    let q: Value = client
        .post(format!("{}/api/v1/quotes", gw.base_url))
        .json(&json!({"apikey": gw.read_key, "symbol": "RELIANCE", "exchange": "NSE"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(q["status"], "success");
    assert_eq!(q["data"]["ltp"], 2500.0);

    let forbidden = client
        .post(format!("{}/api/v1/placeorder", gw.base_url))
        .json(&json!({
            "apikey": gw.read_key,
            "symbol": "RELIANCE",
            "exchange": "NSE",
            "action": "BUY",
            "quantity": 1,
            "pricetype": "MARKET",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden.status(), 403);

    // 4. Remote live toggle strictly refused (403)
    let live_attempt = client
        .post(format!("{}/api/v1/analyzer/toggle", gw.base_url))
        .json(&json!({"apikey": gw.paper_key, "mode": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(live_attempt.status(), 403);

    let live_target = client
        .post(format!("{}/api/v1/analyzer/toggle", gw.base_url))
        .json(&json!({"apikey": gw.paper_key, "target_mode": "live"}))
        .send()
        .await
        .unwrap();
    assert_eq!(live_target.status(), 403);

    // Non-live switch succeeds
    let propose: Value = client
        .post(format!("{}/api/v1/analyzer/toggle", gw.base_url))
        .json(&json!({"apikey": gw.paper_key, "target_mode": "propose"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(propose["data"]["mode"], "propose");
    // Switch back to analyze
    let back: Value = client
        .post(format!("{}/api/v1/analyzer/toggle", gw.base_url))
        .json(&json!({"apikey": gw.paper_key, "mode": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(back["data"]["mode"], "analyze");

    // 5. Data endpoints: multiquotes, depth, history, intervals, symbol, search
    let mq: Value = client
        .post(format!("{}/api/v1/multiquotes", gw.base_url))
        .json(&json!({
            "apikey": gw.read_key,
            "symbols": [
                {"symbol": "RELIANCE", "exchange": "NSE"},
                {"symbol": "TCS", "exchange": "NSE"}
            ]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(mq["results"].as_array().unwrap().len(), 2);

    let depth: Value = client
        .post(format!("{}/api/v1/depth", gw.base_url))
        .json(&json!({"apikey": gw.read_key, "symbol": "RELIANCE", "exchange": "NSE"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(depth["data"]["bids"][0]["price"], 2499.5);

    let hist: Value = client
        .post(format!("{}/api/v1/history", gw.base_url))
        .json(&json!({"apikey": gw.read_key, "symbol": "RELIANCE", "exchange": "NSE"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(hist["data"].as_array().unwrap().len(), 1);

    let search: Value = client
        .post(format!("{}/api/v1/search", gw.base_url))
        .json(&json!({"apikey": gw.read_key, "query": "REL", "exchange": "NSE"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(search["data"][0]["symbol"], "RELIANCE");

    // 6. Place order, smart order, split order, basket order, books, closeposition
    let placed: Value = client
        .post(format!("{}/api/v1/placeorder", gw.base_url))
        .json(&json!({
            "apikey": gw.paper_key,
            "symbol": "RELIANCE",
            "exchange": "NSE",
            "action": "BUY",
            "quantity": 5,
            "pricetype": "MARKET",
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(placed["status"], "success");

    // Smart order to target position_size = 8 should buy exactly 3 more
    let smart: Value = client
        .post(format!("{}/api/v1/placesmartorder", gw.base_url))
        .json(&json!({
            "apikey": gw.paper_key,
            "symbol": "RELIANCE",
            "exchange": "NSE",
            "action": "BUY",
            "quantity": 8,
            "position_size": 8,
            "pricetype": "MARKET",
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(smart["status"], "success");
    assert_eq!(smart["computed_action"], "BUY");
    assert_eq!(smart["computed_quantity"], 3.0);

    // Split order: 5 shares with splitsize 2 => 3 child slices (2, 2, 1)
    let split: Value = client
        .post(format!("{}/api/v1/splitorder", gw.base_url))
        .json(&json!({
            "apikey": gw.paper_key,
            "symbol": "TCS",
            "exchange": "NSE",
            "action": "BUY",
            "quantity": 5,
            "splitsize": 2,
            "pricetype": "MARKET",
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(split["results"].as_array().unwrap().len(), 3);
    assert_eq!(split["results"][0]["status"], "success", "{split}");

    // Resting limit order -> cancelorder
    let lim: Value = client
        .post(format!("{}/api/v1/placeorder", gw.base_url))
        .json(&json!({
            "apikey": gw.paper_key,
            "symbol": "RELIANCE",
            "exchange": "NSE",
            "action": "BUY",
            "quantity": 1,
            "pricetype": "LIMIT",
            "price": 1000.0,
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(lim["status"], "success");
    let lim_id = lim["orderid"].as_str().unwrap();

    let cancelled: Value = client
        .post(format!("{}/api/v1/cancelorder", gw.base_url))
        .json(&json!({"apikey": gw.paper_key, "orderid": lim_id}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cancelled["status"], "success");

    // Close all open positions
    let closed: Value = client
        .post(format!("{}/api/v1/closeposition", gw.base_url))
        .json(&json!({"apikey": gw.paper_key}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(closed["status"], "success");
    assert_eq!(closed["closed"].as_array().unwrap().len(), 2);

    // 7. Native /api/v2 endpoints (exact Decimal strings + audit privacy)
    let preview: Value = client
        .post(format!("{}/api/v2/orders/preview", gw.base_url))
        .header("X-API-Key", &gw.paper_key)
        .json(&json!({
            "symbol": "RELIANCE",
            "exchange": "NSE",
            "side": "BUY",
            "quantity": "10",
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(preview["currency"], "INR");
    assert_eq!(preview["notional"], "25000.00");
    assert!(preview["charges"]["fee"].is_string());
    assert_eq!(preview["risk_gate"]["allowed"], true);

    let health: Value = client
        .get(format!("{}/api/v2/health/latency", gw.base_url))
        .header("Authorization", format!("Bearer {}", gw.read_key))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["status"], "ok");
    assert!(health["latency"]["total_requests"].as_u64().unwrap() >= 10);

    let audit: Value = client
        .get(format!("{}/api/v2/audit?limit=20", gw.base_url))
        .header("X-API-Key", &gw.read_key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let audit_text = audit.to_string();
    assert!(!audit_text.contains(&gw.paper_key));
    assert!(!audit_text.contains(&gw.read_key));
}
