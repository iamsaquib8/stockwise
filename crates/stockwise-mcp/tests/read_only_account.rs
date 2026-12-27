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
