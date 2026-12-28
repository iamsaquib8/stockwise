//! What only reads the paper account must not create it or change its format.

mod common;

use common::{TempDir, offline};
use serde_json::json;
use stockwise_mcp::StockWiseMcpServer;

#[tokio::test]
async fn get_paper_fills_leaves_an_older_account_as_it_is() {
    let dir = TempDir::new();
    let ctx = offline(&dir);
    let sql = include_str!("../../stockwise-engine/tests/fixtures/paper_format_5.sql");
    let db = rusqlite::Connection::open(&ctx.paper_db_path).unwrap();
    db.execute_batch(sql).unwrap();
    drop(db);
    let before = std::fs::read(&ctx.paper_db_path).unwrap();
    let server = StockWiseMcpServer::new(ctx.clone());
    let args = json!({}).as_object().unwrap().clone();
    let answer = server.dispatch_tool("get_paper_fills", &args).await;
    let answer = answer.unwrap();
    assert!(answer["count"].as_u64().unwrap() > 0, "{answer}");
    assert!(before == std::fs::read(&ctx.paper_db_path).unwrap());
    // No copy from before a change of the format either.
    assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 1);
}

/// An AI app sees the user's note with the orders it asks for, and no empty ones.
#[tokio::test]
async fn orders_come_with_the_note_of_the_user() {
    let dir = TempDir::new();
    let ctx = offline(&dir);
    let sql = include_str!("../../stockwise-engine/tests/fixtures/paper_format_5.sql");
    let db = rusqlite::Connection::open(&ctx.paper_db_path).unwrap();
    db.execute_batch(sql).unwrap();
    drop(db);
    let paper = stockwise_engine::PaperBackplane::open(&ctx.paper_db_path).unwrap();
    let id = paper.recent_fills(1).unwrap()[0].client_order_id.clone();
    paper.set_note(&id, "breakout, stop at 1050").unwrap();
    drop(paper);
    let server = StockWiseMcpServer::new(ctx.clone());
    let args = json!({}).as_object().unwrap().clone();
    let answer = server
        .dispatch_tool("get_paper_fills", &args)
        .await
        .unwrap();
    let fills = answer["fills"].as_array().unwrap();
    for fill in fills {
        if fill["client_order_id"] == id.as_str() {
            assert_eq!(fill["note"], "breakout, stop at 1050");
        } else {
            assert!(fill.get("note").is_none(), "{fill}");
        }
        assert!(fill.get("reason").is_none(), "{fill}");
    }
}
