//! An AI app hears where the copy of the paper account is, and a preview makes none.

mod common;

use common::{TempDir, offline};
use rusqlite::Connection;
use serde_json::{Value, json};
use stockwise_mcp::{McpContext, ScratchLedger, StockWiseMcpServer};

const OLD: &str = include_str!("../../stockwise-engine/tests/fixtures/paper_format_5.sql");

fn old_account(dir: &TempDir) -> McpContext {
    let ctx = offline(dir);
    let db = Connection::open(&ctx.paper_db_path).unwrap();
    db.execute_batch(&format!("PRAGMA journal_mode = WAL; {OLD}"))
        .unwrap();
    ctx
}

fn copies(dir: &TempDir) -> usize {
    std::fs::read_dir(&dir.0)
        .unwrap()
        .filter(|e| {
            let name = e.as_ref().unwrap().file_name();
            name.to_string_lossy().starts_with("paper-format-5-")
        })
        .count()
}

fn told(answer: &Value) -> usize {
    let notes = answer["notes"].as_array().unwrap();
    let named = |n: &&Value| n.as_str().unwrap().contains("paper-format-5-");
    notes.iter().filter(named).count()
}

#[tokio::test]
async fn the_first_answer_names_the_copy_and_the_next_does_not() {
    for (tool, arguments) in [
        ("get_paper_positions", json!({})),
        ("get_paper_fills", json!({})),
        ("cancel_paper_order", json!({"order_id": "cli-3"})),
    ] {
        let dir = TempDir::new();
        let server = StockWiseMcpServer::new(old_account(&dir));
        let answer = common::call(&server, tool, arguments).await.unwrap();
        assert_eq!(told(&answer), 1, "{tool}: {answer}");
        assert_eq!(copies(&dir), 1);
        let answer = common::call(&server, "get_paper_fills", json!({}))
            .await
            .unwrap();
        assert_eq!(told(&answer), 0, "{answer}");
        assert_eq!(copies(&dir), 1);
    }
}

/// The account has changed all the same, and no later answer would say so.
#[tokio::test]
async fn an_answer_that_is_an_error_names_the_copy_too() {
    let dir = TempDir::new();
    let server = StockWiseMcpServer::new(old_account(&dir));
    let unknown = json!({"order_id": "nobody"});
    let err = common::call(&server, "cancel_paper_order", unknown.clone())
        .await
        .unwrap_err();
    assert_eq!(err.matches("paper-format-5-").count(), 1, "{err}");
    let err = common::call(&server, "cancel_paper_order", unknown)
        .await
        .unwrap_err();
    assert!(!err.contains("paper-format-5-"), "{err}");
}

#[test]
fn a_copy_for_a_preview_has_the_new_format_and_the_account_keeps_its_own() {
    let dir = TempDir::new();
    let ctx = old_account(&dir);
    let format = |path: &std::path::Path| -> i64 {
        let db = Connection::open(path).unwrap();
        db.query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap()
    };
    let scratch = ScratchLedger::of(&ctx.paper_db_path).unwrap();
    assert_eq!(format(&scratch.path()), 7);
    let beside = std::fs::read_dir(scratch.path().parent().unwrap()).unwrap();
    let names: Vec<_> = beside.map(|e| e.unwrap().file_name()).collect();
    assert!(
        names
            .iter()
            .all(|n| n.to_string_lossy().starts_with("paper.db")),
        "{names:?}"
    );
    assert_eq!(format(&ctx.paper_db_path), 5);
    assert_eq!(copies(&dir), 0);
}
