//! A tool that fails says which kind of failure it is, with the codes of `--json` errors.

mod common;

use common::{TempDir, offline, online, priced};
use serde_json::{Value, json};
use stockwise_mcp::server::DispatchError;
use stockwise_mcp::{McpContext, StockWiseMcpServer, ToolError};

async fn failure(ctx: &McpContext, tool: &str, args: Value) -> ToolError {
    let server = StockWiseMcpServer::new(ctx.clone());
    let args = args.as_object().cloned().unwrap();
    match server.dispatch_tool(tool, &args).await {
        Err(DispatchError::Tool(why)) => why,
        other => panic!("{tool}: {other:?}"),
    }
}

#[tokio::test]
async fn each_kind_of_failure_has_its_code() {
    let dir = TempDir::new();
    let ctx = offline(&dir);
    let newer = dir.0.join("newer.toml");
    std::fs::write(
        &newer,
        "format_version = 2\nname = 'secret name'\nbrand_new = 1\n",
    )
    .unwrap();
    for (tool, args, code, words) in [
        ("get_quote", json!({}), "invalid_input", "`symbol`"),
        (
            "get_quote",
            json!({ "symbol": 5 }),
            "invalid_input",
            "`symbol`",
        ),
        (
            "get_quote",
            json!({ "symbol": "AAPL" }),
            "network",
            "offline",
        ),
        (
            "vault_pull",
            json!({ "symbol": "AAPL" }),
            "network",
            "offline",
        ),
        (
            "run_backtest",
            json!({ "strategy": "nothing", "symbol": "AAPL" }),
            "invalid_input",
            "built-in",
        ),
        (
            "run_backtest",
            json!({ "strategy": newer.to_str().unwrap(), "symbol": "AAPL" }),
            "invalid_input",
            "has format 2",
        ),
        (
            "run_backtest",
            json!({ "strategy": "breakout", "symbol": "AAPL" }),
            "invalid_input",
            "run `vault_pull` first",
        ),
        (
            "cancel_paper_order",
            json!({ "order_id": "none" }),
            "not_found",
            "none",
        ),
    ] {
        let why = failure(&ctx, tool, args).await;
        assert_eq!(why.code, code, "{tool}: {why}");
        assert!(why.message.contains(words), "{tool}: {why}");
        assert!(!why.message.contains("secret"), "{tool}: {why}");
    }
}

#[tokio::test]
async fn saved_data_of_a_newer_version_is_refused_like_a_newer_file() {
    let dir = TempDir::new();
    let ctx = offline(&dir);
    std::fs::create_dir_all(&ctx.vault_dir).unwrap();
    for path in [ctx.vault_dir.join("catalog.db"), ctx.paper_db_path.clone()] {
        let db = rusqlite::Connection::open(path).unwrap();
        db.execute_batch("PRAGMA user_version = 99").unwrap();
    }
    for (tool, args) in [
        ("vault_list", json!({})),
        // It has no other bars here, so it must not only say that it is offline.
        ("get_bars", json!({ "symbol": "AAPL" })),
        ("get_paper_positions", json!({})),
    ] {
        let why = failure(&ctx, tool, args).await;
        assert_eq!(why.code, "invalid_input", "{tool}: {why}");
        assert!(why.message.contains("has format 99"), "{tool}: {why}");
        assert!(why.message.contains("update stockwise"), "{tool}: {why}");
    }
}

#[tokio::test]
async fn practice_orders_fail_with_the_same_codes() {
    let dir = TempDir::new();
    let mut ctx = online(&dir, |path| path.contains("AAPL").then(|| priced(100))).await;
    let order = |symbol: &str, limit: &str| json!({ "side": "buy", "symbol": symbol, "qty": "1", "limit": limit });
    let failure = async |ctx: &McpContext, tool: &str, args: Value| {
        let server = StockWiseMcpServer::new(ctx.clone()).staging();
        let args = args.as_object().cloned().unwrap();
        match server.dispatch_tool(tool, &args).await {
            Err(DispatchError::Tool(why)) => why,
            other => panic!("{tool}: {other:?}"),
        }
    };
    let stage = "stage_practice_order";
    for (tool, args, code) in [
        (stage, order("INFY.NS", "100"), "invalid_input"),
        (stage, order("ZZZZ", "100"), "not_found"),
        // Too far from the last price.
        (stage, order("AAPL", "150"), "rejected"),
        ("cancel_practice_order", json!({ "id": "none" }), "rejected"),
    ] {
        let why = failure(&ctx, tool, args).await;
        assert_eq!(why.code, code, "{tool}: {why}");
    }
    ctx.router = None;
    let why = failure(&ctx, stage, order("AAPL", "100")).await;
    assert_eq!(why.code, "network", "{why}");
}

#[tokio::test]
async fn an_order_that_cannot_be_checked_is_rejected_and_an_unknown_share_not_found() {
    let dir = TempDir::new();
    let mut ctx = online(&dir, |path| path.contains("AAPL").then(|| priced(100))).await;
    let order = |symbol: &str| json!({ "side": "buy", "symbol": symbol, "qty": "1" });
    for (tool, args) in [
        ("place_paper_order", order("ZZZZ")),
        ("get_quote", json!({ "symbol": "ZZZZ" })),
    ] {
        let why = failure(&ctx, tool, args).await;
        assert_eq!(why.code, "not_found", "{tool}: {why}");
    }
    ctx.risk_source = Some(std::sync::Arc::new(|| {
        Err("the settings file is gone".into())
    }));
    let why = failure(&ctx, "place_paper_order", order("AAPL")).await;
    assert_eq!(why.code, "rejected", "{why}");
    assert!(why.message.contains("risk limits are not known"), "{why}");
}

/// The rules look at a symbol with fewer weeks than they need.
#[test]
fn too_little_history_of_a_symbol_in_the_rules_is_the_input() {
    let why = stockwise_venues::references::TooFewBars {
        needed: 20,
        size: "weekly",
        symbol: "MSFT".into(),
        ready: 3,
    };
    assert_eq!(stockwise_mcp::error_code(&why), Some("invalid_input"));
    let text = why.to_string();
    assert_eq!(
        text,
        "the rules need 20 weekly bars of MSFT from before the test, and its prices give 3"
    );
}
