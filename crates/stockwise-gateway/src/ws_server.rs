//! Local WebSocket multiplexer server (`ws://127.0.0.1:8765`) built on `tokio-tungstenite`.
//!
//! Protocol:
//! 1. Client connects and authenticates within 5 seconds:
//!    `{"action": "authenticate", "api_key": "swk_..."}` (also accepts `"apikey"`).
//! 2. Client subscribes/unsubscribes using OpenAlgo-compatible messages:
//!    `{"action": "subscribe", "symbol": "RELIANCE", "exchange": "NSE", "mode": 1, "priority": "P1"}`
//!    or system channels: `{"action": "subscribe", "channel": "risk"|"order_update"|"webhooks"|"proposals"|"sync"|"workspace"}`.
//! 3. On disconnect, every subscription owned by the client is cleaned up deterministically.

use crate::auth::{AuthManager, VerifyOutcome};
use crate::state::openalgo_to_instrument;
use crate::ws::{
    EventHub, StreamMode, SubDecision, SubPriority, SystemChannel, WsEvent, reconnect_backoff,
};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;
use stockwise_types::InstrumentId;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast::error::RecvError;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

const AUTH_TIMEOUT: Duration = Duration::from_secs(5);
const STALE_SWEEP_INTERVAL: Duration = Duration::from_secs(2);

/// Serve the unified WebSocket multiplexer on `listener` until shutdown.
pub async fn serve_ws(
    listener: TcpListener,
    hub: Arc<EventHub>,
    auth: Arc<AuthManager>,
) -> std::io::Result<()> {
    // Spawn background staleness watchdog sweep.
    let watchdog_hub = Arc::clone(&hub);
    let watchdog = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(STALE_SWEEP_INTERVAL);
        loop {
            ticker.tick().await;
            let now_ns = Utc::now().timestamp_nanos_opt().unwrap_or(0);
            watchdog_hub.sweep_stale(now_ns);
        }
    });

    let result = loop {
        match listener.accept().await {
            Ok((stream, _peer)) => {
                let h = Arc::clone(&hub);
                let a = Arc::clone(&auth);
                tokio::spawn(async move {
                    handle_connection(stream, h, a).await;
                });
            }
            Err(err) => break Err(err),
        }
    };
    watchdog.abort();
    result
}

async fn handle_connection(stream: TcpStream, hub: Arc<EventHub>, auth: Arc<AuthManager>) {
    let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
        return;
    };
    let (mut sink, mut rx) = ws.split();

    // Step 1: Mandatory authenticated handshake within AUTH_TIMEOUT.
    let auth_msg = match timeout(AUTH_TIMEOUT, rx.next()).await {
        Ok(Some(Ok(Message::Text(text)))) => text,
        _ => {
            let _ = sink
                .send(Message::Text(
                    json!({
                        "type": "auth",
                        "status": "error",
                        "message": "Authentication required within 5 seconds"
                    })
                    .to_string()
                    .into(),
                ))
                .await;
            let _ = sink.close().await;
            return;
        }
    };

    let parsed_auth: Value = serde_json::from_str(&auth_msg).unwrap_or(Value::Null);
    let action = parsed_auth
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let candidate = parsed_auth
        .get("api_key")
        .or_else(|| parsed_auth.get("apikey"))
        .and_then(Value::as_str)
        .unwrap_or_default();

    if !action.eq_ignore_ascii_case("authenticate") {
        let _ = sink
            .send(Message::Text(
                json!({
                    "type": "auth",
                    "status": "error",
                    "message": "First message must be {\"action\": \"authenticate\", \"api_key\": \"...\"}"
                })
                .to_string()
                .into(),
            ))
            .await;
        let _ = sink.close().await;
        return;
    }

    let identity = match auth.verify(candidate) {
        VerifyOutcome::Ok(id) => id,
        VerifyOutcome::Unauthorized => {
            let _ = sink
                .send(Message::Text(
                    json!({
                        "type": "auth",
                        "status": "error",
                        "message": "Invalid API key"
                    })
                    .to_string()
                    .into(),
                ))
                .await;
            let _ = sink.close().await;
            return;
        }
        VerifyOutcome::RateLimited { .. } => {
            let _ = sink
                .send(Message::Text(
                    json!({
                        "type": "auth",
                        "status": "error",
                        "message": "Rate limit exceeded"
                    })
                    .to_string()
                    .into(),
                ))
                .await;
            let _ = sink.close().await;
            return;
        }
    };

    let client_id = hub.next_client_id();
    hub.subs
        .lock()
        .expect("subs lock")
        .register_client(client_id);

    if sink
        .send(Message::Text(
            json!({
                "type": "auth",
                "status": "success",
                "client_id": client_id,
                "key_name": identity.key_name,
            })
            .to_string()
            .into(),
        ))
        .await
        .is_err()
    {
        hub.subs.lock().expect("subs lock").remove_client(client_id);
        return;
    }

    let mut events = hub.subscribe_events();
    let mut symbol_modes: BTreeMap<InstrumentId, StreamMode> = BTreeMap::new();
    let mut channels: BTreeSet<SystemChannel> = BTreeSet::new();

    // Step 2: Bidirectional event pump + control frame handling.
    loop {
        tokio::select! {
            incoming = rx.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        let Ok(cmd) = serde_json::from_str::<Value>(&text) else {
                            continue;
                        };
                        let ack = handle_command(
                            &cmd,
                            client_id,
                            &hub,
                            &mut symbol_modes,
                            &mut channels,
                        );
                        if let Some(reply) = ack
                            && sink.send(Message::Text(reply.to_string().into())).await.is_err()
                        {
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(data))) => {
                        if sink.send(Message::Pong(data)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    _ => {}
                }
            }
            ev = events.recv() => {
                match ev {
                    Ok(event) => {
                        if let Some(wire) = filter_event(&event, &symbol_modes, &channels)
                            && sink.send(Message::Text(wire.to_string().into())).await.is_err()
                        {
                            break;
                        }
                    }
                    Err(RecvError::Lagged(skipped)) => {
                        let warn = json!({
                            "type": "warning",
                            "event": "lagged",
                            "skipped": skipped,
                        });
                        if sink.send(Message::Text(warn.to_string().into())).await.is_err() {
                            break;
                        }
                    }
                    Err(RecvError::Closed) => break,
                }
            }
        }
    }

    // Always release client subscriptions on exit so ref-counts hit zero accurately.
    hub.subs.lock().expect("subs lock").remove_client(client_id);
}

fn handle_command(
    cmd: &Value,
    client_id: u64,
    hub: &EventHub,
    symbol_modes: &mut BTreeMap<InstrumentId, StreamMode>,
    channels: &mut BTreeSet<SystemChannel>,
) -> Option<Value> {
    let action = cmd
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();

    match action.as_str() {
        "ping" => Some(json!({
            "type": "pong",
            "ts_ns": Utc::now().timestamp_nanos_opt().unwrap_or(0),
        })),
        "subscribe" => {
            if let Some(ch_name) = cmd.get("channel").and_then(Value::as_str) {
                return match SystemChannel::parse(ch_name) {
                    Some(ch) => {
                        channels.insert(ch);
                        Some(json!({
                            "type": "subscribe",
                            "status": "success",
                            "channel": ch.as_str(),
                        }))
                    }
                    None => Some(json!({
                        "type": "subscribe",
                        "status": "error",
                        "message": format!("unknown channel `{ch_name}`"),
                    })),
                };
            }

            let mode = StreamMode::from_value(cmd.get("mode"));
            let priority = SubPriority::from_str_lossy(cmd.get("priority").and_then(Value::as_str));

            let items = extract_symbol_items(cmd);
            if items.is_empty() {
                return Some(json!({
                    "type": "subscribe",
                    "status": "error",
                    "message": "subscribe requires `symbol` or `channel`",
                }));
            }

            let mut results = Vec::with_capacity(items.len());
            for (exchange, symbol) in items {
                match openalgo_to_instrument(&exchange, &symbol) {
                    Ok(inst) => {
                        let decision = hub.subs.lock().expect("subs lock").subscribe(
                            client_id,
                            inst.clone(),
                            priority,
                            mode,
                        );
                        symbol_modes.insert(inst.clone(), mode);
                        let delivery = match decision {
                            SubDecision::PollRest { .. } => "poll_rest",
                            _ => "stream_ws",
                        };
                        results.push(json!({
                            "symbol": symbol,
                            "exchange": exchange,
                            "status": "success",
                            "delivery": delivery,
                        }));
                    }
                    Err(e) => results.push(json!({
                        "symbol": symbol,
                        "exchange": exchange,
                        "status": "error",
                        "message": e,
                    })),
                }
            }
            Some(json!({
                "type": "subscribe",
                "status": "success",
                "results": results,
            }))
        }
        "unsubscribe" => {
            if let Some(ch_name) = cmd.get("channel").and_then(Value::as_str) {
                if let Some(ch) = SystemChannel::parse(ch_name) {
                    channels.remove(&ch);
                }
                return Some(json!({
                    "type": "unsubscribe",
                    "status": "success",
                    "channel": ch_name,
                }));
            }
            let items = extract_symbol_items(cmd);
            for (exchange, symbol) in items {
                if let Ok(inst) = openalgo_to_instrument(&exchange, &symbol) {
                    hub.subs
                        .lock()
                        .expect("subs lock")
                        .unsubscribe(client_id, &inst);
                    symbol_modes.remove(&inst);
                }
            }
            Some(json!({
                "type": "unsubscribe",
                "status": "success",
            }))
        }
        "publish" => {
            // Only the benign `workspace` sync channel may be published by clients (TUI <-> Web sync).
            let ch_name = cmd
                .get("channel")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if SystemChannel::parse(ch_name) == Some(SystemChannel::Workspace) {
                let data = cmd.get("data").cloned().unwrap_or(Value::Null);
                hub.publish_system(SystemChannel::Workspace, data);
                Some(json!({
                    "type": "publish",
                    "status": "success",
                    "channel": "workspace",
                }))
            } else {
                Some(json!({
                    "type": "publish",
                    "status": "error",
                    "message": "clients may only publish to the `workspace` channel",
                }))
            }
        }
        _ => Some(json!({
            "type": "error",
            "message": format!("unsupported action `{action}`"),
        })),
    }
}

fn extract_symbol_items(cmd: &Value) -> Vec<(String, String)> {
    if let Some(arr) = cmd.get("symbols").and_then(Value::as_array) {
        return arr
            .iter()
            .filter_map(|item| {
                let sym = item.get("symbol")?.as_str()?.to_string();
                let ex = item
                    .get("exchange")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                Some((ex, sym))
            })
            .collect();
    }
    if let Some(sym) = cmd.get("symbol").and_then(Value::as_str) {
        let ex = cmd
            .get("exchange")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        return vec![(ex, sym.to_string())];
    }
    Vec::new()
}

fn filter_event(
    event: &WsEvent,
    symbol_modes: &BTreeMap<InstrumentId, StreamMode>,
    channels: &BTreeSet<SystemChannel>,
) -> Option<Value> {
    match event {
        WsEvent::Tick { instrument, .. } => {
            let mode = *symbol_modes.get(instrument)?;
            Some(event.to_wire_json(mode))
        }
        WsEvent::Depth { instrument, .. } => {
            let mode = *symbol_modes.get(instrument)?;
            if mode == StreamMode::Depth {
                Some(event.to_wire_json(mode))
            } else {
                None
            }
        }
        WsEvent::System { channel, .. } => {
            if channels.contains(channel) {
                Some(event.to_wire_json(StreamMode::Quote))
            } else {
                None
            }
        }
    }
}

/// Optional helper loop that connects to an upstream WebSocket URL (mock or broker bridge),
/// forwards incoming ticks into `hub`, and reconnects with exponential backoff.
pub async fn run_upstream_ws_bridge(
    url: String,
    hub: Arc<EventHub>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let mut attempt = 0_u32;
    loop {
        if *shutdown.borrow() {
            break;
        }
        match tokio_tungstenite::connect_async(&url).await {
            Ok((mut ws, _)) => {
                attempt = 0;
                loop {
                    tokio::select! {
                        changed = shutdown.changed() => {
                            if changed.is_ok() && *shutdown.borrow() {
                                return;
                            }
                        }
                        msg = ws.next() => {
                            match msg {
                                Some(Ok(Message::Text(text))) => {
                                    if let Ok(tick) = serde_json::from_str::<stockwise_types::Tick>(&text) {
                                        let now_ns = Utc::now().timestamp_nanos_opt().unwrap_or(0);
                                        hub.publish_tick(&tick, now_ns);
                                    }
                                }
                                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                                _ => {}
                            }
                        }
                    }
                }
            }
            Err(_) => {
                attempt = attempt.saturating_add(1);
            }
        }
        let delay = reconnect_backoff(attempt);
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    return;
                }
            }
        }
    }
}
