//! The user's real shares are there only for an app that the user allows to read them.

mod common;

use common::{TempDir, call, offline};
use rmcp::ServerHandler;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use stockwise_mcp::real::TOOL_NAMES;
use stockwise_mcp::{AskReal, RealShares, StockWiseMcpServer, all_tools};

/// A server that may show them while the switch is on, the switch, and what was read.
fn server(
    dir: &TempDir,
) -> (
    StockWiseMcpServer,
    Arc<AtomicBool>,
    Arc<Mutex<Vec<AskReal>>>,
) {
    let (on, asked) = (
        Arc::new(AtomicBool::new(true)),
        Arc::new(Mutex::new(vec![])),
    );
    let (switch, heard) = (Arc::clone(&on), Arc::clone(&asked));
    let real = RealShares {
        allowed: Arc::new(move || switch.load(SeqCst)),
        read: Arc::new(move |question| {
            heard.lock().unwrap().push(question);
            let trades: Vec<Value> = (0..150).map(|n| json!({ "n": n })).collect();
            Box::pin(async move { Ok(json!({ "money": "real", "trades": trades })) })
        }),
    };
    let server = StockWiseMcpServer::new(offline(dir)).showing_real_shares(real);
    (server, on, asked)
}

fn args(tool: &str) -> Value {
    match tool {
        "get_real_trades" => json!({ "symbol": "INFY.NS" }),
        _ => json!({}),
    }
}

/// Neither listed nor callable, and called anyway it is a tool that nobody has ever heard of.
async fn is_gone(server: &StockWiseMcpServer) {
    let about = server.get_info().instructions.unwrap();
    assert!(!about.to_lowercase().contains("real shares"), "{about}");
    for tool in TOOL_NAMES {
        assert!(server.get_tool(tool).is_none(), "{tool}");
        for args in [args(tool), json!({ "unknown": 1 })] {
            let refused = call(server, tool, args.clone()).await.unwrap_err();
            let made_up = call(server, "get_unreal_shares", args).await.unwrap_err();
            assert_eq!(refused, made_up);
        }
    }
}

#[tokio::test]
async fn without_the_users_yes_there_is_no_trace_of_the_tools() {
    let dir = TempDir::new();
    is_gone(&StockWiseMcpServer::new(offline(&dir))).await;
    // Nor does any usual tool name them.
    let usual = serde_json::to_string(&all_tools()).unwrap();
    assert!(
        !usual.contains("get_real_") && !usual.contains("real shares"),
        "{usual}"
    );

    let (server, on, asked) = server(&dir);
    assert!(server.get_tool("get_real_holdings").is_some());
    let only_reads = server.clone().reading_only();
    assert!(only_reads.get_tool("get_real_holdings").is_some());
    // Taken back while the server runs.
    on.store(false, SeqCst);
    is_gone(&server).await;
    is_gone(&only_reads).await;
    // An app that is for reading only does not get them by that.
    is_gone(&StockWiseMcpServer::new(offline(&dir)).reading_only()).await;
    assert!(asked.lock().unwrap().is_empty());
}

/// `--read-only` is about what an app can change, not about what it can see.
#[tokio::test]
async fn an_app_for_reading_only_gets_these_three_more_and_no_order_tool() {
    let dir = TempDir::new();
    let (server, _, asked) = server(&dir);
    let without = StockWiseMcpServer::new(offline(&dir)).reading_only();
    // Whichever was said first, and also when practice orders are on.
    let first = server.clone().reading_only().staging();
    for only_reads in [first, server.staging().reading_only()] {
        for tool in TOOL_NAMES {
            assert!(call(&only_reads, tool, args(tool)).await.is_ok(), "{tool}");
        }
        for tool in stockwise_mcp::TOOL_NAMES {
            let offered = only_reads.get_tool(tool).is_some();
            assert_eq!(offered, without.get_tool(tool).is_some(), "{tool}");
        }
        let order = json!({ "side": "buy", "symbol": "AAPL", "qty": "1", "limit": "1" });
        for tool in ["place_paper_order", "cancel_paper_order"]
            .iter()
            .chain(stockwise_mcp::staged::TOOL_NAMES)
        {
            assert!(only_reads.get_tool(tool).is_none(), "{tool}");
            let refused = call(&only_reads, tool, order.clone()).await.unwrap_err();
            assert!(refused.contains("--read-only"), "{tool}: {refused}");
        }
        let about = only_reads.get_info().instructions.unwrap();
        assert!(about.contains("for reading only") && about.contains("real shares"));
    }
    assert_eq!(asked.lock().unwrap().len(), 6);
    assert!(!dir.0.join("paper.db").exists());
}

#[tokio::test]
async fn with_it_the_tools_only_read_and_say_what_the_numbers_are() {
    let dir = TempDir::new();
    let (server, _, asked) = server(&dir);
    let about = server.get_info().instructions.unwrap();
    assert!(about.contains("real shares"), "{about}");
    for tool in TOOL_NAMES {
        let listed = server.get_tool(tool).unwrap();
        assert_eq!(listed.annotations.unwrap().read_only_hint, Some(true));
        assert!(listed.description.unwrap().starts_with("Only reads: "));
        let answer = call(&server, tool, args(tool)).await.unwrap();
        assert!(answer["about"].as_str().unwrap().contains("not advice"));
    }
    let returns = call(&server, "get_real_returns", json!({ "to": "2026-03-31" })).await;
    assert!(returns.is_ok());
    let symbol = "INFY.NS".to_string();
    let to = Some("2026-03-31".to_string());
    assert_eq!(
        *asked.lock().unwrap(),
        [
            AskReal::Holdings,
            AskReal::Trades { symbol },
            AskReal::Returns { to: None },
            AskReal::Returns { to },
        ]
    );
    let next = json!({ "symbol": "INFY.NS", "skip": 100 });
    let next = call(&server, "get_real_trades", next).await.unwrap();
    assert_eq!(next["trades"].as_array().unwrap().len(), 50);
    assert_eq!(next["total"], 150);
    assert!(next["cut"].as_str().unwrap().contains("of 150"));
}
