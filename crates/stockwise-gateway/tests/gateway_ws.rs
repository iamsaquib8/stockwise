//! Offline end-to-end integration tests for the unified WebSocket multiplexer (`ws://127.0.0.1:8765`).

use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use stockwise_engine::{PaperBackplane, PriceList};
use stockwise_gateway::{
    ApiKeyScope, AuditLog, AuthManager, EventHub, GatewayMode, GatewayState, StaticQuoteProvider,
    UpstreamCommand, create_key, openalgo_to_instrument, run_upstream_ws_bridge, serve, serve_ws,
};
use stockwise_types::{Currency, Money, Price, Qty, RiskLimits, SessionState, Tick};
use stockwise_venues::MemoryKeyring;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

async fn recv_json(
    rx: &mut (impl StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin),
) -> Value {
    let msg = timeout(Duration::from_secs(3), rx.next())
        .await
        .expect("ws recv timeout")
        .expect("ws stream ended")
        .expect("ws error");
    match msg {
        Message::Text(text) => serde_json::from_str(&text).expect("valid json"),
        other => panic!("expected text frame, got {other:?}"),
    }
}

#[tokio::test]
async fn ws_multiplexer_auth_fanout_cleanup_staleness_and_bridge() {
    let keyring = MemoryKeyring::new();
    let paper_key = create_key(&keyring, "bot", ApiKeyScope::Paper, None, 1000)
        .unwrap()
        .plaintext;

    let quotes = Arc::new(StaticQuoteProvider::new());
    let reliance = openalgo_to_instrument("NSE", "RELIANCE").unwrap();
    let now_ns = Utc::now().timestamp_nanos_opt().unwrap();
    quotes.set_tick(Tick {
        instrument: reliance.clone(),
        ts_ns: now_ns,
        last: Price::try_new(dec!(2500)).unwrap(),
        size: Qty::new(dec!(100)),
        bid: Some(Price::try_new(dec!(2499.5)).unwrap()),
        ask: Some(Price::try_new(dec!(2500.5)).unwrap()),
        session: SessionState::Regular,
    });

    let mut backplane = PaperBackplane::open_in_memory().unwrap();
    backplane
        .deposit(Money::new(dec!(1_000_000), Currency::INR))
        .unwrap();

    let (up_tx, mut up_rx) = mpsc::unbounded_channel();
    let hub = EventHub::new(2, 60_000_000_000);
    hub.set_upstream_sender(up_tx);

    let auth = AuthManager::from_backend(&keyring, vec![]).unwrap();
    let state = GatewayState::new_with_ws(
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
        auth.clone(),
        hub.clone(),
        None,
        None,
    );

    let http_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = serve(http_listener, state).await;
    });

    let ws_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let ws_hub = hub.clone();
    let ws_auth = auth.clone();
    tokio::spawn(async move {
        let _ = serve_ws(ws_listener, ws_hub, ws_auth).await;
    });
    let ws_url = format!("ws://{ws_addr}");

    // 1. Unauthenticated client rejected.
    let (bad_ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let (mut bad_tx, mut bad_rx) = bad_ws.split();
    bad_tx
        .send(Message::Text(
            json!({"action": "authenticate", "api_key": "nope"})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let err_ack = recv_json(&mut bad_rx).await;
    assert_eq!(err_ack["status"], "error");

    // 2. Two authenticated clients connect and subscribe to RELIANCE (LTP vs QUOTE).
    let (ws1, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let (mut tx1, mut rx1) = ws1.split();
    tx1.send(Message::Text(
        json!({"action": "authenticate", "api_key": paper_key})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    assert_eq!(recv_json(&mut rx1).await["status"], "success");

    let (ws2, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let (mut tx2, mut rx2) = ws2.split();
    tx2.send(Message::Text(
        json!({"action": "authenticate", "apikey": paper_key})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    assert_eq!(recv_json(&mut rx2).await["status"], "success");

    // Client 1 subscribes LTP (mode 1) + order_update + risk + workspace.
    tx1.send(Message::Text(
        json!({"action": "subscribe", "symbol": "RELIANCE", "exchange": "NSE", "mode": 1, "priority": "P0"})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    assert_eq!(
        recv_json(&mut rx1).await["results"][0]["delivery"],
        "stream_ws"
    );
    assert_eq!(
        up_rx.recv().await.unwrap(),
        UpstreamCommand::Subscribe(reliance.clone())
    );

    tx1.send(Message::Text(
        json!({"action": "subscribe", "channel": "order_update"})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    assert_eq!(recv_json(&mut rx1).await["status"], "success");

    tx1.send(Message::Text(
        json!({"action": "subscribe", "channel": "workspace"})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    assert_eq!(recv_json(&mut rx1).await["status"], "success");

    // Client 2 subscribes QUOTE (mode 2) on the same symbol -> ref-count = 2, no duplicate upstream Subscribe.
    tx2.send(Message::Text(
        json!({"action": "subscribe", "symbol": "RELIANCE", "exchange": "NSE", "mode": 2})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    assert_eq!(recv_json(&mut rx2).await["status"], "success");
    assert!(up_rx.try_recv().is_err());

    // 3. Mock upstream WS server feeds a tick through `run_upstream_ws_bridge` -> fanned out to both clients.
    let mock_up = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mock_addr = mock_up.local_addr().unwrap();
    let tick = Tick {
        instrument: reliance.clone(),
        ts_ns: now_ns,
        last: Price::try_new(dec!(2512.50)).unwrap(),
        size: Qty::new(dec!(42)),
        bid: Some(Price::try_new(dec!(2512.00)).unwrap()),
        ask: Some(Price::try_new(dec!(2513.00)).unwrap()),
        session: SessionState::Regular,
    };
    let tick_json = serde_json::to_string(&tick).unwrap();
    tokio::spawn(async move {
        if let Ok((stream, _)) = mock_up.accept().await
            && let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await
        {
            let _ = ws.send(Message::Text(tick_json.into())).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    });
    let (stop_tx, stop_rx) = watch::channel(false);
    let bridge_hub = hub.clone();
    tokio::spawn(run_upstream_ws_bridge(
        format!("ws://{mock_addr}"),
        bridge_hub,
        stop_rx,
    ));

    let ev1 = recv_json(&mut rx1).await;
    let ev2 = recv_json(&mut rx2).await;
    assert_eq!(ev1["mode"], 1);
    assert_eq!(ev1["ltp"], 2512.5);
    assert!(ev1.get("bid").is_none()); // LTP mode omits bid/ask
    assert_eq!(ev2["mode"], 2);
    assert_eq!(ev2["bid"], 2512.0);
    assert_eq!(ev2["ask"], 2513.0);
    let _ = stop_tx.send(true);

    // 4. Client 2 publishes workspace sync -> client 1 receives it; publishing `risk` is refused.
    tx2.send(Message::Text(
        json!({"action": "publish", "channel": "workspace", "data": {"active_symbol": "TCS.NS"}})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    assert_eq!(recv_json(&mut rx2).await["status"], "success");
    let ws_sync = recv_json(&mut rx1).await;
    assert_eq!(ws_sync["channel"], "workspace");
    assert_eq!(ws_sync["data"]["active_symbol"], "TCS.NS");

    tx2.send(Message::Text(
        json!({"action": "publish", "channel": "risk", "data": {"kill": false}})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    assert_eq!(recv_json(&mut rx2).await["status"], "error");

    // 5. HTTP /api/v1/placeorder broadcasts `order_update` over WS, and /api/v2/ws/status reports telemetry.
    let client = reqwest::Client::new();
    let placed: Value = client
        .post(format!("http://{http_addr}/api/v1/placeorder"))
        .json(&json!({
            "apikey": paper_key,
            "symbol": "RELIANCE",
            "exchange": "NSE",
            "action": "BUY",
            "quantity": 1,
            "pricetype": "MARKET",
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(placed["status"], "success");
    let ord_ev = recv_json(&mut rx1).await;
    assert_eq!(ord_ev["channel"], "order_update");
    assert_eq!(ord_ev["data"]["symbol"], "RELIANCE");

    let status: Value = client
        .get(format!("http://{http_addr}/api/v2/ws/status"))
        .header("X-API-Key", &paper_key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["active_clients"], 2);
    assert_eq!(status["streaming_symbols"], 1);
    assert_eq!(status["p0_symbols"], 1);

    // 6. Stale feed refuses order execution with 503 Service Unavailable.
    hub.sweep_stale(now_ns + 120_000_000_000);
    let refused = client
        .post(format!("http://{http_addr}/api/v1/placeorder"))
        .json(&json!({
            "apikey": paper_key,
            "symbol": "RELIANCE",
            "exchange": "NSE",
            "action": "BUY",
            "quantity": 1,
            "pricetype": "MARKET",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 503);

    // 7. Disconnecting client 1 leaves RELIANCE active; disconnecting client 2 triggers upstream Unsubscribe.
    drop(tx1);
    drop(rx1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(up_rx.try_recv().is_err());

    drop(tx2);
    drop(rx2);
    let unsub = timeout(Duration::from_secs(2), up_rx.recv())
        .await
        .expect("unsubscribe timeout")
        .expect("upstream channel closed");
    assert_eq!(unsub, UpstreamCommand::Unsubscribe(reliance));
}
