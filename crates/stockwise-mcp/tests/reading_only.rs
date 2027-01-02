//! An app that is connected for reading only cannot change the paper account in any way.

mod common;

use common::{TempDir, call, offline, online, priced};
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use stockwise_engine::TestLog;
use stockwise_mcp::server::DispatchError;
use stockwise_mcp::{McpContext, RealShares, StockWiseMcpServer, TOOL_NAMES, staged};
use stockwise_types::{Bar, InstrumentId, Price};
use stockwise_vault::{SegmentKind, Vault};

const OLD: &str = include_str!("../../stockwise-engine/tests/fixtures/paper_format_5.sql");

/// Every tool that is left, and a call of it that works.
fn offered() -> Vec<(&'static str, Value)> {
    let order = json!({ "side": "buy", "symbol": "AAPL", "qty": "1" });
    vec![
        ("get_quote", json!({ "symbol": "AAPL" })),
        ("get_bars", json!({ "symbol": "AAPL" })),
        ("get_orderbook", json!({ "symbol": "BTCUSDT" })),
        ("find_symbol", json!({ "query": "Example" })),
        ("list_venues", json!({})),
        ("vault_list", json!({})),
        ("vault_pull", json!({ "symbol": "AAPL" })),
        ("vault_verify", json!({})),
        ("vault_export", json!({ "symbol": "AAPL" })),
        ("list_strategies", json!({})),
        (
            "check_strategy",
            json!({ "strategy": "name = 'b'\nkind = 'breakout'\norder_qty = '1'" }),
        ),
        (
            "run_backtest",
            json!({ "strategy": "breakout", "symbol": "AAPL" }),
        ),
        ("compare_paper_run", json!({ "strategy": "breakout" })),
        (
            "check_signals",
            json!({ "strategy": "breakout", "symbols": "AAPL" }),
        ),
        ("get_saved_signals", json!({ "score": true })),
        ("get_paper_positions", json!({})),
        ("get_paper_fills", json!({})),
        ("list_proposed_orders", json!({})),
        ("preview_order", order),
        ("list_watchlists", json!({})),
    ]
}

/// What it could do elsewhere, with arguments that work there.
fn hidden() -> Vec<(&'static str, Value)> {
    let order = json!({ "side": "buy", "symbol": "AAPL", "qty": "1" });
    let practice = json!({ "side": "buy", "symbol": "AAPL", "qty": "1", "limit": "100" });
    vec![
        ("place_paper_order", order),
        ("cancel_paper_order", json!({ "order_id": "waits" })),
        ("stage_practice_order", practice),
        ("list_practice_orders", json!({})),
        ("cancel_practice_order", json!({ "id": "abc123" })),
        ("create_watchlist", json!({ "name": "test" })),
        (
            "add_to_watchlist",
            json!({ "name": "test", "symbols": ["AAPL"] }),
        ),
        (
            "remove_from_watchlist",
            json!({ "name": "test", "symbols": ["AAPL"] }),
        ),
        ("delete_watchlist", json!({ "name": "test" })),
    ]
}

/// An account with a waiting order that the current price of 100 would fill.
async fn with_waiting_order(dir: &TempDir) -> McpContext {
    let price = Arc::new(std::sync::atomic::AtomicI64::new(100));
    let shown = Arc::clone(&price);
    let ctx = online(dir, move |_| {
        Some(priced(shown.load(std::sync::atomic::Ordering::SeqCst)))
    })
    .await;
    price.store(120, std::sync::atomic::Ordering::SeqCst);
    let usual = StockWiseMcpServer::new(ctx.clone());
    let waits = json!({ "side": "buy", "symbol": "AAPL", "qty": "1", "limit": "110", "client_order_id": "waits" });
    let placed = call(&usual, "place_paper_order", waits).await.unwrap();
    assert!(placed["event"]["Accepted"].is_object(), "{placed}");
    price.store(100, std::sync::atomic::Ordering::SeqCst);
    ctx
}

fn reading_only(ctx: McpContext) -> StockWiseMcpServer {
    let compare: stockwise_mcp::RunComparer = Arc::new(|_| Box::pin(async { Ok(json!({})) }));
    let server = StockWiseMcpServer::new(ctx).comparing_runs(compare);
    // Also when the user has turned on orders for the practice account, in either order.
    server.staging().reading_only().staging()
}

/// The files of the account. SQLite's `-shm` holds only locks.
fn account(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.path().is_file())
        .map(|entry| (entry.file_name().into_string().unwrap(), entry.path()))
        .filter(|(name, _)| !name.ends_with("-shm"))
        .map(|(name, path)| (name, std::fs::read(path).unwrap()))
        .collect();
    files.sort();
    files
}

async fn call_everything(server: &StockWiseMcpServer) {
    for (tool, args) in offered().into_iter().chain(hidden()) {
        // Some fail for want of prices, which is no reason to change the account either.
        let _ = call(server, tool, args).await;
    }
}

#[tokio::test]
async fn no_tool_changes_the_account_by_a_byte() {
    let dir = TempDir::new();
    let ctx = with_waiting_order(&dir).await;
    let before = account(&dir.0);
    let server = reading_only(ctx.clone());
    call_everything(&server).await;
    assert!(before == account(&dir.0), "paper.db has changed");
    assert!(!dir.0.join("staged").exists());

    // Nor when the user lets the app read their real shares, which gives it three tools more.
    let real = RealShares {
        allowed: Arc::new(|| true),
        read: Arc::new(|_| Box::pin(async { Ok(json!({ "trades": [] })) })),
    };
    let server = server.showing_real_shares(real);
    call_everything(&server).await;
    for tool in stockwise_mcp::real::TOOL_NAMES {
        let args = match *tool {
            "get_real_trades" => json!({ "symbol": "AAPL" }),
            _ => json!({}),
        };
        call(&server, tool, args).await.unwrap();
    }
    assert!(before == account(&dir.0), "paper.db has changed");

    // The same calls do change it without the option, so this test sees a change.
    call_everything(&StockWiseMcpServer::new(ctx)).await;
    assert!(before != account(&dir.0));
}

/// As a crash leaves it: part of the account is still in the write-ahead log.
#[tokio::test]
async fn an_account_after_a_crash_or_of_an_earlier_version_stays_as_it_is() {
    for sql in [
        OLD.to_string(),
        format!("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0; {OLD}"),
    ] {
        let (running, dir) = (TempDir::new(), TempDir::new());
        let db = Connection::open(running.0.join("paper.db")).unwrap();
        db.execute_batch(&sql).unwrap();
        for (name, bytes) in account(&running.0) {
            std::fs::write(dir.0.join(name), bytes).unwrap();
        }
        let before = account(&dir.0);
        let ctx = online(&dir, |_| Some(priced(100))).await;
        let server = reading_only(ctx);
        call_everything(&server).await;
        assert!(before == account(&dir.0), "paper.db has changed");
        let fills = call(&server, "get_paper_fills", json!({})).await.unwrap();
        assert!(fills["count"].as_u64().unwrap() > 0, "{fills}");
    }
}

/// SQLite keeps what is not in the account yet beside the file itself, not beside a link to it.
#[cfg(unix)]
#[tokio::test]
async fn the_age_of_an_account_behind_a_link_is_that_of_its_last_change() {
    let (real, dir) = (TempDir::new(), TempDir::new());
    let file = real.0.join("actual.db");
    let db = Connection::open(&file).unwrap();
    let wal = "PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;";
    db.execute_batch(&format!("{wal} {OLD}")).unwrap();
    let old = std::fs::File::options().write(true).open(&file).unwrap();
    old.set_modified(SystemTime::now() - Duration::from_secs(10 * 86_400))
        .unwrap();
    std::os::unix::fs::symlink(&file, dir.0.join("paper.db")).unwrap();
    let server = reading_only(offline(&dir));
    let told = call(&server, "get_paper_positions", json!({}))
        .await
        .unwrap();
    let note = told["note"].as_str().unwrap();
    assert!(note.contains("less than a minute ago"), "{note}");
}

/// The list of tests is the one thing beside prices that such an app adds to: a try that is not in there would make a later
/// one look better than it is.
#[tokio::test]
async fn a_finished_backtest_leaves_only_prices_and_its_line_in_the_list_of_tests() {
    const DAY: i64 = 86_400 * 1_000_000_000;
    let dir = TempDir::new();
    let ctx = McpContext {
        test_log: Some(TestLog::beside(&dir.0.join("paper.db"))),
        ..offline(&dir)
    };
    let id: InstrumentId = "AAPL".parse().unwrap();
    let bars: Vec<Bar> = (0..90)
        .map(|day| {
            let price = Price::try_new((100 + day % 9 * day).into()).unwrap();
            Bar {
                instrument: id.clone(),
                open_ts_ns: 19_000 * DAY + day * DAY,
                close_ts_ns: 19_000 * DAY + day * DAY + DAY / 4,
                open: price,
                high: price,
                low: price,
                close: price,
                volume: 1_000_000.into(),
            }
        })
        .collect();
    let vault = Vault::open(&ctx.vault_dir).unwrap();
    vault.write_bars(&id, SegmentKind::Bars1d, &bars).unwrap();
    drop(vault);
    let test = json!({ "strategy": "breakout", "compare_with": "sma-cross", "symbol": "AAPL" });
    let answer = call(&reading_only(ctx), "run_backtest", test).await;
    let answer = answer.unwrap();
    assert_eq!(answer["strategies"].as_array().unwrap().len(), 2);
    let left = std::fs::read_dir(&dir.0).unwrap();
    let mut left: Vec<_> = left.map(|entry| entry.unwrap().file_name()).collect();
    left.sort();
    assert_eq!(left, ["tested-curves", "tested.jsonl", "vault"]);
    let list = std::fs::read_to_string(dir.0.join("tested.jsonl")).unwrap();
    assert_eq!(list.lines().count(), 2, "{list}");
    let log = TestLog::beside(&dir.0.join("paper.db"));
    for entry in log.read().unwrap().entries {
        let curves = log.curves(&entry).expect("each test keeps its curves");
        let pct = entry.results.as_ref().unwrap().return_pct;
        assert_eq!(curves.strategy.return_pct, pct);
        let end = curves.strategy.pct.last().unwrap().unwrap();
        assert!((end - pct).abs() < 0.0001, "{end} {pct}");
        assert!(curves.holding.is_some() && !curves.years.is_empty());
    }
}

#[tokio::test]
async fn an_app_without_an_account_creates_none() {
    let dir = TempDir::new();
    let ctx = online(&dir, |_| Some(priced(100))).await;
    let server = reading_only(ctx);
    call_everything(&server).await;
    assert_eq!(account(&dir.0), []);
    let none = call(&server, "get_paper_positions", json!({})).await;
    assert_eq!(none.unwrap()["ledger_exists"], false);
}

#[tokio::test]
async fn hidden_tools_are_refused_with_the_reason() {
    let dir = TempDir::new();
    let ctx = with_waiting_order(&dir).await;
    let server = reading_only(ctx);
    for (tool, args) in hidden() {
        // Before the arguments are looked at, too.
        for args in [args, json!({ "unknown": 1 })] {
            let args: Map<String, Value> = args.as_object().unwrap().clone();
            let Err(DispatchError::Tool(refused)) = server.dispatch_tool(tool, &args).await else {
                panic!("{tool} was not refused");
            };
            assert_eq!(refused.code, "rejected");
            assert!(refused.message.contains("--read-only"), "{refused}");
            assert!(refused.message.contains(tool), "{refused}");
        }
    }
    for other in ["Place_Paper_Order", "place_paper_order ", "place_order"] {
        let refused = call(&server, other, json!({})).await.unwrap_err();
        assert_eq!(refused, "UnknownTool");
    }
}

/// Together the two lists are all tools there are, so a new tool has to be put in one of them.
#[test]
fn every_tool_is_either_offered_or_hidden() {
    let named = |list: Vec<(&'static str, Value)>| list.into_iter().map(|(name, _)| name);
    let mut both: Vec<&str> = named(offered()).chain(named(hidden())).collect();
    let mut all: Vec<&str> = [TOOL_NAMES, staged::TOOL_NAMES].concat();
    both.sort_unstable();
    all.sort_unstable();
    assert_eq!(both, all);
}

#[tokio::test]
async fn positions_are_shown_with_their_age_and_a_waiting_order_goes_on_waiting() {
    let dir = TempDir::new();
    let ctx = with_waiting_order(&dir).await;
    let earlier = SystemTime::now() - Duration::from_secs(3 * 3600 + 60);
    for entry in std::fs::read_dir(&dir.0).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            let file = std::fs::File::options().write(true).open(path).unwrap();
            file.set_modified(earlier).unwrap();
        }
    }
    let server = reading_only(ctx.clone());
    let seen = call(&server, "get_paper_positions", json!({}))
        .await
        .unwrap();
    assert_eq!(seen["open_orders"].as_array().unwrap().len(), 1, "{seen}");
    assert_eq!(seen["positions"], json!([]), "{seen}");
    assert!(seen["as_of"].as_str().unwrap().ends_with('Z'), "{seen}");
    let note = seen["note"].as_str().unwrap();
    assert!(note.contains("3 hours ago"), "{note}");
    assert!(note.contains("were not checked"), "{note}");

    // A connection as it always was fills it.
    let usual = StockWiseMcpServer::new(ctx);
    let filled = call(&usual, "get_paper_positions", json!({}))
        .await
        .unwrap();
    assert_eq!(filled["open_orders"], json!([]), "{filled}");
}
