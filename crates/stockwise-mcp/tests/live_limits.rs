//! The limits of a paper order are the ones that hold when it is sent.

mod common;

use common::{TempDir, call, online, priced};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use stockwise_mcp::StockWiseMcpServer;

fn order(side: &str, qty: &str) -> Value {
    json!({ "side": side, "symbol": "AAPL", "qty": qty })
}

#[tokio::test]
async fn a_kill_switch_or_an_unreadable_file_stops_a_running_server_but_not_exits() {
    let dir = TempDir::new();
    let mut ctx = online(&dir, |_| Some(priced(100))).await;
    let now = Arc::new(Mutex::new(Ok(ctx.risk_limits)));
    let shared = now.clone();
    ctx.risk_source = Some(Arc::new(move || shared.lock().unwrap().clone()));
    let start = ctx.risk_limits;
    let server = StockWiseMcpServer::new(ctx);
    let place =
        async |side: &str, qty: &str| call(&server, "place_paper_order", order(side, qty)).await;
    let preview = async |side: &str, qty: &str| {
        let preview = call(&server, "preview_order", order(side, qty)).await;
        preview.unwrap()
    };

    let bought = place("buy", "10").await.unwrap();
    assert!(bought["event"]["Filled"].is_object(), "{bought}");
    let mut waiting = order("buy", "1");
    waiting["limit"] = json!("50");
    let waiting = call(&server, "place_paper_order", waiting).await.unwrap();
    assert!(waiting["event"]["Accepted"].is_object(), "{waiting}");

    *now.lock().unwrap() = Err("stockwise.toml cannot be used: line 3".to_string());
    let refused = place("buy", "1").await.unwrap_err();
    assert!(
        refused.contains("line 3") && refused.contains("reduce"),
        "{refused}"
    );
    assert!(
        place("sell", "11").await.is_err(),
        "that would open a short"
    );
    let refused = preview("buy", "1").await;
    assert_eq!(refused["allowed"], false, "{refused}");
    assert!(
        refused["reject_reason"]
            .as_str()
            .unwrap()
            .contains("line 3")
    );
    assert_eq!(preview("sell", "4").await["allowed"], true);
    let sold = place("sell", "4").await.unwrap();
    assert!(sold["event"]["Filled"].is_object(), "{sold}");
    assert!(sold["notes"].to_string().contains("line 3"), "{sold}");
    let state = call(&server, "get_paper_positions", json!({}))
        .await
        .unwrap();
    assert_eq!(state["open_orders"].as_array().unwrap().len(), 1, "{state}");
    assert!(state["notes"].to_string().contains("line 3"), "{state}");

    let mut armed = start;
    armed.kill_switch_armed = true;
    *now.lock().unwrap() = Ok(armed);
    let refused = place("buy", "1").await.unwrap();
    assert!(refused["event"]["Rejected"].is_object(), "{refused}");
    assert_eq!(preview("buy", "1").await["allowed"], false);
    let sold = place("sell", "4").await.unwrap();
    assert!(sold["event"]["Filled"].is_object(), "{sold}");

    *now.lock().unwrap() = Ok(start);
    assert!(place("buy", "1").await.unwrap()["event"]["Filled"].is_object());
}

#[tokio::test]
async fn a_waiting_exit_fills_while_the_limits_are_unknown_and_an_entry_waits() {
    let dir = TempDir::new();
    let price = Arc::new(Mutex::new(100));
    let quoted = price.clone();
    let mut ctx = online(&dir, move |_| Some(priced(*quoted.lock().unwrap()))).await;
    let now = Arc::new(Mutex::new(Ok(ctx.risk_limits)));
    let shared = now.clone();
    ctx.risk_source = Some(Arc::new(move || shared.lock().unwrap().clone()));
    let start = ctx.risk_limits;
    let server = StockWiseMcpServer::new(ctx);
    let place = async |side: &str, limit: Option<&str>| {
        let mut args = order(side, "10");
        if let Some(limit) = limit {
            args["limit"] = json!(limit);
        }
        call(&server, "place_paper_order", args).await.unwrap()
    };
    let waiting = async || {
        let state = call(&server, "get_paper_positions", json!({})).await;
        state.unwrap()["open_orders"].as_array().unwrap().clone()
    };
    place("buy", None).await;
    place("sell", Some("120")).await;
    place("buy", Some("50")).await;

    *now.lock().unwrap() = Err("line 3".to_string());
    *price.lock().unwrap() = 130;
    let left = waiting().await;
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0]["side"], "Buy", "{left:?}");
    *price.lock().unwrap() = 40;
    assert_eq!(waiting().await.len(), 1, "the entry has to wait");
    *now.lock().unwrap() = Ok(start);
    assert_eq!(waiting().await.len(), 0);
}

#[tokio::test]
async fn a_switch_armed_while_prices_are_fetched_stops_the_waiting_entry() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let dir = TempDir::new();
    let (reached, armed) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let (at_venue, switch) = (reached.clone(), armed.clone());
    let mut ctx = online(&dir, move |_| {
        // The user arms the switch while the venue is still answering.
        let reached = at_venue.load(SeqCst);
        switch.fetch_or(reached, SeqCst);
        Some(priced(if reached { 49 } else { 100 }))
    })
    .await;
    let (start, switch) = (ctx.risk_limits, armed.clone());
    ctx.risk_source = Some(Arc::new(move || {
        let mut limits = start;
        limits.kill_switch_armed = switch.load(SeqCst);
        Ok(limits)
    }));
    let server = StockWiseMcpServer::new(ctx);
    let mut waiting = order("buy", "1");
    waiting["limit"] = json!("50");
    call(&server, "place_paper_order", waiting).await.unwrap();
    reached.store(true, SeqCst);
    let state = call(&server, "get_paper_positions", json!({})).await;
    let state = state.unwrap();
    assert!(armed.load(SeqCst));
    assert!(state["positions"].as_array().unwrap().is_empty(), "{state}");
}
