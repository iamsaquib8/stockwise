//! `check_signals` and `get_saved_signals`: what is asked of the program, and what an app may not do.

mod common;

use common::{TempDir, call, offline};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use stockwise_mcp::{AskSignals, StockWiseMcpServer};

type Asked = Arc<Mutex<Vec<AskSignals>>>;

/// A server whose program answers with 250 signals, and what it was asked.
fn server(dir: &TempDir) -> (StockWiseMcpServer, Asked) {
    let asked = Asked::default();
    let heard = Arc::clone(&asked);
    let answer = move |question| -> stockwise_mcp::Compared {
        heard.lock().unwrap().push(question);
        let signals: Vec<Value> = (0..250).map(|n| json!({ "n": n })).collect();
        Box::pin(async move { Ok(json!({ "signals": signals, "not_shown": 3 })) })
    };
    let server = StockWiseMcpServer::new(offline(dir)).reading_signals(Arc::new(answer));
    (server, asked)
}

fn saves(asked: &Asked) -> Vec<bool> {
    let asked = std::mem::take(&mut *asked.lock().unwrap());
    let saves = asked.iter().map(|one| match one {
        AskSignals::Check { save, .. } => save.is_ok(),
        other => panic!("{other:?}"),
    });
    saves.collect()
}

#[tokio::test]
async fn a_check_is_saved_unless_the_app_or_the_user_says_no() {
    let dir = TempDir::new();
    let (server, asked) = server(&dir);
    let check = json!({ "strategy": "sma-cross", "symbols": "AAPL, INFY.NS" });
    let mut without = check.clone();
    without["save"] = json!(false);
    let answer = call(&server, "check_signals", check.clone()).await.unwrap();
    assert!(answer["note"].as_str().unwrap().contains("not advice"));
    call(&server, "check_signals", without.clone())
        .await
        .unwrap();
    assert_eq!(saves(&asked), [true, false]);

    // For reading only it is never saved, and there is no argument to ask for it.
    let server = server.reading_only();
    call(&server, "check_signals", check).await.unwrap();
    assert_eq!(saves(&asked), [false]);
    for save in [true, false] {
        without["save"] = json!(save);
        let refused = call(&server, "check_signals", without.clone()).await;
        assert!(refused.unwrap_err().contains("unknown argument `save`"));
    }
}

#[tokio::test]
async fn what_cannot_be_checked_is_refused_before_the_program_is_asked() {
    let dir = TempDir::new();
    let (server, asked) = server(&dir);
    let secret = dir.0.join("secret.txt");
    std::fs::write(&secret, "sk-live-0123456789").unwrap();
    for (tool, args, says) in [
        ("check_signals", json!({ "symbols": "AAPL" }), "`strategy`"),
        (
            "check_signals",
            json!({ "strategy": "sma-cross" }),
            "either `symbols` or `group`",
        ),
        (
            "check_signals",
            json!({ "strategy": "sma-cross", "symbols": "AAPL", "group": "india" }),
            "either `symbols` or `group`",
        ),
        (
            "check_signals",
            json!({ "strategy": "sma-cross", "symbols": " , " }),
            "no symbols",
        ),
        (
            "check_signals",
            json!({ "strategy": secret, "symbols": "AAPL" }),
            "strategy file",
        ),
        (
            "get_saved_signals",
            json!({ "strategy": secret }),
            "strategy file",
        ),
        (
            "get_saved_signals",
            json!({ "score": true, "limit": 5 }),
            "leave out `limit`",
        ),
    ] {
        let why = call(&server, tool, args.clone()).await.unwrap_err();
        assert!(why.contains(says), "{args}: {why}");
        assert!(!why.contains("sk-live"), "{why}");
    }
    assert!(asked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn many_saved_signals_come_in_parts() {
    let dir = TempDir::new();
    let (server, asked) = server(&dir);
    let (mut args, mut seen) = (json!({ "all": true }), 0);
    for (rows, left) in [(100, "150 are left"), (100, "50 are left"), (50, "of 250")] {
        let answer = call(&server, "get_saved_signals", args.clone())
            .await
            .unwrap();
        assert_eq!(answer["signals"].as_array().unwrap().len(), rows);
        assert_eq!(answer["signals"][0]["n"], seen);
        assert_eq!(
            (&answer["total"], &answer["not_shown"]),
            (&json!(250), &json!(3))
        );
        assert!(answer["cut"].as_str().unwrap().contains(left), "{answer}");
        seen += rows;
        args["skip"] = json!(seen);
    }
    let saved = AskSignals::Saved {
        symbols: Vec::new(),
        strategy: None,
        all: true,
    };
    assert_eq!(asked.lock().unwrap()[0], saved);
}
