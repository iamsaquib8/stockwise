//! Finding a symbol by company name, and unknown-symbol hints matching the CLI.

mod common;

use common::{TempDir, offline};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};
use stockwise_mcp::server::DispatchError;
use stockwise_mcp::{McpContext, StockWiseMcpServer, ToolError, all_tools};
use stockwise_venues::{BinanceFeed, CoinbaseFeed, KeylessRouter, YahooFeed};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A local HTTP server returning `(status, body)` for each request and counting paths seen.
async fn local_server(
    respond: impl Fn(&str) -> (&'static str, String) + Send + Sync + 'static,
) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_task = Arc::clone(&seen);
    let respond = Arc::new(respond);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0_u8; 4096];
            let n = socket.read(&mut buf).await.unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]).into_owned();
            let path = request.split_whitespace().nth(1).unwrap_or("").to_string();
            seen_task.lock().unwrap().push(path.clone());
            let (status, body) = respond(&path);
            let reply = format!(
                "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(reply.as_bytes()).await;
        }
    });
    (url, seen)
}

fn router_to(dir: &TempDir, binance: &str, coinbase: &str, yahoo: &str) -> McpContext {
    let router = KeylessRouter::from_feeds(
        BinanceFeed::with_base_url(binance).unwrap(),
        CoinbaseFeed::with_base_url(coinbase).unwrap(),
        YahooFeed::with_base_url(yahoo).unwrap(),
    );
    McpContext {
        router: Some(router),
        ..offline(dir)
    }
}

async fn call_err(server: &StockWiseMcpServer, tool: &str, args: Value) -> ToolError {
    let args = args.as_object().cloned().unwrap();
    match server.dispatch_tool(tool, &args).await {
        Err(DispatchError::Tool(why)) => why,
        other => panic!("{tool}: expected tool error, got {other:?}"),
    }
}

async fn call_ok(server: &StockWiseMcpServer, tool: &str, args: Value) -> Value {
    let args = args.as_object().cloned().unwrap();
    server.dispatch_tool(tool, &args).await.unwrap()
}

#[tokio::test]
async fn find_symbol_returns_bounded_sanitized_matches_with_exchange_and_currency() {
    let dir = TempDir::new();
    let long_name = format!("Example\u{1b}[2J\u{7} {}", "A".repeat(120));
    let oversized_symbol = format!("{}.NS", "X".repeat(35));
    // 8 input quotes:
    // - 1 CURRENCY quote (filtered out by quoteType)
    // - 1 oversized symbol (38 chars > 32, dropped instead of truncated)
    // = 6 valid quotes remaining, capped to MAX_TOOL_MATCHES = 5.
    let search_body = json!({
        "quotes": [
            {
                "symbol": "EXMP.NS",
                "shortname": long_name,
                "exchange": "NSI",
                "exchDisp": "NSE",
                "quoteType": "EQUITY"
            },
            {
                "symbol": "EXMP.BO",
                "longname": "Example Industries",
                "exchange": "BSE",
                "quoteType": "EQUITY"
            },
            {
                "symbol": "VOD.L",
                "shortname": "Example UK",
                "exchDisp": "London",
                "quoteType": "EQUITY"
            },
            {
                "symbol": "PNC.L",
                "shortname": "Example Pence",
                "exchDisp": "London",
                "currency": "GBp",
                "quoteType": "ETF"
            },
            {
                "symbol": "EXMP",
                "quoteType": "EQUITY"
            },
            {
                "symbol": "USDINR=X",
                "shortname": "USD/INR",
                "quoteType": "CURRENCY"
            },
            {
                "symbol": oversized_symbol,
                "shortname": "Too Long Symbol",
                "quoteType": "EQUITY"
            },
            {
                "symbol": "EXTRA.NS",
                "shortname": "Sixth Valid",
                "exchDisp": "NSE",
                "quoteType": "EQUITY"
            }
        ]
    })
    .to_string();
    let (url, seen) = local_server(move |_| ("200 OK", search_body.clone())).await;
    let server = StockWiseMcpServer::new(router_to(&dir, &url, &url, &url));

    let out = call_ok(&server, "find_symbol", json!({ "query": "Example" })).await;
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(
        seen[0],
        "/v1/finance/search?q=Example&quotesCount=8&newsCount=0"
    );

    assert_eq!(out["count"], 5, "{out}");
    let matches = out["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 5, "{out}");

    // 1st match: exchDisp wins over exchange, control chars removed, name capped at 80 chars,
    // INR comes from `.NS` suffix.
    let first = &matches[0];
    assert_eq!(first["symbol"], "EXMP.NS");
    let first_name = first["name"].as_str().unwrap();
    assert!(!first_name.chars().any(char::is_control), "{first_name:?}");
    assert_eq!(first_name.chars().count(), 80, "{first_name:?}");
    assert_eq!(first["exchange"], "NSE");
    assert_eq!(first["currency"], "INR");
    assert_eq!(first["currency_note"], Value::Null);

    // 2nd match: falls back to `longname` and `exchange`, and flags BSE metadata.
    assert_eq!(matches[1]["symbol"], "EXMP.BO");
    assert_eq!(matches[1]["name"], "Example Industries");
    assert_eq!(matches[1]["exchange"], "BSE");
    assert_eq!(matches[1]["currency"], "INR");
    assert!(matches[1]["bse_note"].as_str().unwrap().contains("BSE"));
    assert!(matches[1].get("bse_scrip_code").is_none());

    // 3rd match: London listing without currency -> null, never guessed.
    assert_eq!(matches[2]["symbol"], "VOD.L");
    assert_eq!(matches[2]["exchange"], "London");
    assert_eq!(matches[2]["currency"], Value::Null);
    assert!(
        matches[2]["currency_note"]
            .as_str()
            .unwrap()
            .contains("not known")
    );

    // 4th match: London listing with sub-unit GBp -> null with note, never mislabelled GBP.
    assert_eq!(matches[3]["symbol"], "PNC.L");
    assert_eq!(matches[3]["currency"], Value::Null);
    assert!(
        matches[3]["currency_note"]
            .as_str()
            .unwrap()
            .contains("GBp")
    );

    // 5th match: missing name and exchange stay null, US ticker currency is USD.
    assert_eq!(matches[4]["symbol"], "EXMP");
    assert_eq!(matches[4]["name"], Value::Null);
    assert_eq!(matches[4]["exchange"], Value::Null);
    assert_eq!(matches[4]["currency"], "USD");
}

#[tokio::test]
async fn find_symbol_handles_no_match() {
    let dir = TempDir::new();
    let (url, _) = local_server(|_| ("200 OK", r#"{"quotes":[]}"#.to_string())).await;
    let server = StockWiseMcpServer::new(router_to(&dir, &url, &url, &url));

    let out = call_ok(&server, "find_symbol", json!({ "query": "NoSuchCo" })).await;
    assert_eq!(out["count"], 0, "{out}");
    assert_eq!(out["matches"], json!([]));
    assert!(
        out["note"].as_str().unwrap().contains("No matching"),
        "{out}"
    );
}

#[tokio::test]
async fn find_symbol_normalizes_bse_scrip_codes_and_tags_bse_matches() {
    let dir = TempDir::new();
    let body = json!({
        "quotes": [
            {
                "symbol": "543210.BO",
                "shortname": "Micro Cap Ltd",
                "exchDisp": "BSE",
                "quoteType": "EQUITY"
            }
        ]
    })
    .to_string();
    let (url, seen) = local_server(move |_| ("200 OK", body.clone())).await;
    let server = StockWiseMcpServer::new(router_to(&dir, &url, &url, &url));

    let out = call_ok(&server, "find_symbol", json!({ "query": "543210" })).await;
    let seen = seen.lock().unwrap().clone();
    assert_eq!(
        seen,
        vec!["/v1/finance/search?q=543210.BO&quotesCount=8&newsCount=0"]
    );
    assert_eq!(out["query"], "543210");
    assert_eq!(out["count"], 1);
    assert_eq!(out["matches"][0]["symbol"], "543210.BO");
    assert_eq!(out["matches"][0]["bse_scrip_code"], "543210");
    assert!(
        out["matches"][0]["bse_note"]
            .as_str()
            .unwrap()
            .contains("T/XT/Z")
    );

    let (empty_url, _) = local_server(|_| ("200 OK", r#"{"quotes":[]}"#.to_string())).await;
    let empty_server = StockWiseMcpServer::new(router_to(&dir, &empty_url, &empty_url, &empty_url));
    for raw in ["543210", "50032", "BSE:500325", "500325.BO"] {
        let empty = call_ok(&empty_server, "find_symbol", json!({ "query": raw })).await;
        assert_eq!(empty["count"], 0, "{raw}: {empty}");
        let note = empty["note"].as_str().unwrap();
        assert!(
            note.contains("does not map numeric BSE scrip codes directly"),
            "{raw}: {note}"
        );
        assert!(note.contains("RELIANCE.BO"), "{raw}: {note}");
        assert!(!note.contains("get_quote"), "{raw}: {note}");
        assert!(!note.contains("543210.BO"), "{raw}: {note}");
    }
}

#[tokio::test]
async fn find_symbol_reports_no_connection_when_offline_or_unreachable() {
    let dir = TempDir::new();
    let offline_server = StockWiseMcpServer::new(offline(&dir));
    let why = call_err(&offline_server, "find_symbol", json!({ "query": "Acme" })).await;
    assert_eq!(why.code, "network", "{why}");
    assert!(
        why.message.contains("no connection") || why.message.contains("without a connection"),
        "{why}"
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let server = StockWiseMcpServer::new(router_to(&dir, &closed_url, &closed_url, &closed_url));
    let why = call_err(&server, "find_symbol", json!({ "query": "Acme" })).await;
    assert_eq!(why.code, "network", "{why}");
    assert!(why.message.contains("no connection"), "{why}");
}

#[tokio::test]
async fn find_symbol_reports_slow_answer_as_timeout() {
    let dir = TempDir::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _keep = socket;
                tokio::time::sleep(Duration::from_secs(10)).await;
            });
        }
    });
    let server = StockWiseMcpServer::new(router_to(&dir, &url, &url, &url));
    let started = Instant::now();
    let why = call_err(&server, "find_symbol", json!({ "query": "SlowCo" })).await;
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "waited {:?}",
        started.elapsed()
    );
    assert_eq!(why.code, "network", "{why}");
    assert!(why.message.contains("timed out"), "{why}");
}

#[tokio::test]
async fn find_symbol_reports_broken_answers_without_echoing_query() {
    let dir = TempDir::new();
    let secret_query = "PrivateQueryName";
    for (status, body) in [
        ("200 OK", "not json at all"),
        ("200 OK", r#"{"quotes":null}"#),
        ("200 OK", "{}"),
        ("500 Internal Server Error", "oops"),
    ] {
        let reply_body = body.to_string();
        let (url, _) = local_server(move |_| (status, reply_body.clone())).await;
        let server = StockWiseMcpServer::new(router_to(&dir, &url, &url, &url));
        let why = call_err(&server, "find_symbol", json!({ "query": secret_query })).await;
        assert_eq!(why.code, "venue", "{status} {body}: {why}");
        assert!(why.message.contains("no usable answer"), "{why}");
        assert!(!why.message.contains(secret_query), "{why}");
    }
}

#[tokio::test]
async fn find_symbol_rejects_oversized_or_control_char_query_without_echoing_it() {
    let dir = TempDir::new();
    let (url, seen) = local_server(|_| ("200 OK", r#"{"quotes":[]}"#.to_string())).await;
    let server = StockWiseMcpServer::new(router_to(&dir, &url, &url, &url));

    let too_long = "Q".repeat(101);
    let with_ctrl = "Acme\u{7}Corp";
    for bad in ["   ", too_long.as_str(), with_ctrl] {
        let why = call_err(&server, "find_symbol", json!({ "query": bad })).await;
        assert_eq!(why.code, "invalid_input", "{why}");
        if bad != "   " {
            assert!(!why.message.contains(bad), "{why}");
        }
    }
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn find_symbol_is_read_only_and_calls_only_yahoo() {
    let dir = TempDir::new();
    let other_hits = Arc::new(AtomicUsize::new(0));
    let other_task = Arc::clone(&other_hits);
    let (other_url, _) = local_server(move |_| {
        other_task.fetch_add(1, Ordering::SeqCst);
        ("200 OK", "{}".to_string())
    })
    .await;
    let (yahoo_url, yahoo_seen) = local_server(|_| {
        (
            "200 OK",
            r#"{"quotes":[{"symbol":"EXMP.NS","shortname":"Example Ltd","exchDisp":"NSE","quoteType":"EQUITY"}]}"#
                .to_string(),
        )
    })
    .await;

    let tool = all_tools()
        .into_iter()
        .find(|t| t.name == "find_symbol")
        .expect("find_symbol tool must be registered");
    let annotations = tool.annotations.expect("annotations");
    assert_eq!(annotations.read_only_hint, Some(true));
    assert_eq!(annotations.destructive_hint, Some(false));
    assert_eq!(annotations.open_world_hint, Some(true));

    let server = StockWiseMcpServer::new(router_to(&dir, &other_url, &other_url, &yahoo_url));
    let out = call_ok(&server, "find_symbol", json!({ "query": "Example Ltd" })).await;
    assert_eq!(out["count"], 1);
    assert_eq!(yahoo_seen.lock().unwrap().len(), 1);
    assert_eq!(other_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn find_symbol_works_in_read_only_mode() {
    let dir = TempDir::new();
    let (yahoo_url, yahoo_seen) = local_server(|_| {
        (
            "200 OK",
            r#"{"quotes":[{"symbol":"EXMP.NS","shortname":"Example Ltd","exchDisp":"NSE","quoteType":"EQUITY"}]}"#
                .to_string(),
        )
    })
    .await;
    let server = StockWiseMcpServer::new(router_to(&dir, &yahoo_url, &yahoo_url, &yahoo_url))
        .staging()
        .reading_only();
    let out = call_ok(&server, "find_symbol", json!({ "query": "Example Ltd" })).await;
    assert_eq!(out["count"], 1, "{out}");
    assert_eq!(out["matches"][0]["symbol"], "EXMP.NS", "{out}");
    assert_eq!(yahoo_seen.lock().unwrap().len(), 1);
    assert!(!dir.0.join("paper.db").exists());
    assert!(!dir.0.join("staged").exists());
}

#[tokio::test]
async fn unknown_symbol_errors_name_the_same_matches_as_the_cli() {
    let dir = TempDir::new();
    let suzlon = r#"{"quotes":[
        {"symbol":"SUZLON.NS","shortname":"Suzlon Energy\u001b[2J","quoteType":"EQUITY"},
        {"symbol":"SUZLON","shortname":"typed","quoteType":"EQUITY"},
        {"symbol":"SUZLON.BO","shortname":"Suzlon Energy","quoteType":"EQUITY"},
        {"symbol":"TCS","shortname":"Example US","quoteType":"EQUITY"},
        {"symbol":"B.NS","shortname":"B","quoteType":"EQUITY"}]}"#;
    let searches = Arc::new(AtomicUsize::new(0));
    let searches_task = Arc::clone(&searches);
    let (url, _) = local_server(move |path| {
        if path.starts_with("/v1/finance/search") {
            searches_task.fetch_add(1, Ordering::SeqCst);
            return ("200 OK", suzlon.to_string());
        }
        if path.contains("AAPL") {
            let body = json!({
                "chart": {
                    "result": [{
                        "meta": {
                            "regularMarketPrice": 100,
                            "chartPreviousClose": 100,
                            "gmtoffset": 0,
                            "exchangeTimezoneName": "UTC"
                        },
                        "timestamp": [
                            1_764_547_200,
                            1_764_633_600,
                            1_764_720_000,
                            1_764_806_400,
                            1_764_892_800
                        ],
                        "indicators": {
                            "quote": [{
                                "open": [100, 100, 100, 100, 100],
                                "high": [101, 101, 101, 101, 101],
                                "low": [99, 99, 99, 99, 99],
                                "close": [100, 100, 100, 100, 100],
                                "volume": [1000, 1000, 1000, 1000, 1000]
                            }]
                        }
                    }],
                    "error": null
                }
            })
            .to_string();
            return ("200 OK", body);
        }
        (
            "404 Not Found",
            r#"{"chart":{"result":null,"error":{"code":"Not Found"}}}"#.to_string(),
        )
    })
    .await;
    let server = StockWiseMcpServer::new(router_to(&dir, &url, &url, &url));

    // Table match: zero Yahoo search calls.
    let hdfc = call_err(&server, "get_quote", json!({ "symbol": "NSE:HDFC" })).await;
    assert_eq!(hdfc.code, "not_found", "{hdfc}");
    assert!(
        hdfc.message
            .ends_with("(did you mean HDFCBANK.NS, HDFCLIFE.NS, HDFCAMC.NS?)"),
        "{hdfc}"
    );
    assert_eq!(searches.load(Ordering::SeqCst), 0);

    // Table match on get_bars and vault_pull too.
    let bars = call_err(&server, "get_bars", json!({ "symbol": "SBI.NS" })).await;
    assert_eq!(bars.code, "not_found", "{bars}");
    assert!(bars.message.ends_with("(did you mean SBIN.NS?)"), "{bars}");

    let pull = call_err(&server, "vault_pull", json!({ "symbol": "NSE:HDFC" })).await;
    assert_eq!(pull.code, "not_found", "{pull}");
    assert!(
        pull.message
            .ends_with("(did you mean HDFCBANK.NS, HDFCLIFE.NS, HDFCAMC.NS?)"),
        "{pull}"
    );

    // Space-containing ambiguous name: table match without any network call.
    let tata = call_err(&server, "get_quote", json!({ "symbol": "Tata Motors" })).await;
    assert_eq!(tata.code, "invalid_input", "{tata}");
    assert!(
        tata.message
            .ends_with("(did you mean TMPV.NS (passenger), TMCV.NS (commercial)?)"),
        "{tata}"
    );
    assert_eq!(searches.load(Ordering::SeqCst), 0);

    // Yahoo fallback: filters out typed symbol and keeps first 3 matches, exact CLI format.
    let err = call_err(&server, "get_quote", json!({ "symbol": "SUZLON" })).await;
    assert_eq!(err.code, "not_found", "{err}");
    assert!(
        err.message.ends_with(
            "(did you mean SUZLON.NS (Suzlon Energy[2J), SUZLON.BO (Suzlon Energy), AUTO:TCS (Example US)?)"
        ),
        "{err}"
    );
    assert_eq!(searches.load(Ordering::SeqCst), 1);

    // run_backtest with unknown symbol (single and comma-separated).
    let bt = call_err(
        &server,
        "run_backtest",
        json!({ "strategy": "sma-cross", "symbol": "SUZLON" }),
    )
    .await;
    assert_eq!(bt.code, "not_found", "{bt}");
    assert!(bt.message.contains("did you mean SUZLON.NS"), "{bt}");

    let multi = call_err(
        &server,
        "run_backtest",
        json!({ "strategy": "sma-cross", "symbols": "AAPL,HDFC" }),
    )
    .await;
    assert_eq!(multi.code, "not_found", "{multi}");
    assert!(
        multi
            .message
            .ends_with("(did you mean HDFCBANK.NS, HDFCLIFE.NS, HDFCAMC.NS?)"),
        "{multi}"
    );
}

#[tokio::test]
async fn run_backtest_symbol_hint_ignores_one_letter_symbol_before_unknown_one() {
    let dir = TempDir::new();
    let seen_queries = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen_task = Arc::clone(&seen_queries);
    let (url, _) = local_server(move |path| {
        if path.starts_with("/v1/finance/search") {
            seen_task.lock().unwrap().push(path.to_string());
            let body = if path.contains("q=ZZZQX") {
                r#"{"quotes":[
                    {"symbol":"ZZZQX.NS","shortname":"Example Unknown Co","quoteType":"EQUITY"},
                    {"symbol":"ZZZQX.BO","shortname":"Example Unknown Co","quoteType":"EQUITY"}]}"#
            } else {
                r#"{"quotes":[
                    {"symbol":"A.NS","shortname":"Wrong One Letter Co","quoteType":"EQUITY"}]}"#
            };
            return ("200 OK", body.to_string());
        }
        if path.starts_with("/v8/finance/chart/A?") {
            let body = json!({
                "chart": {
                    "result": [{
                        "meta": {
                            "regularMarketPrice": 100,
                            "chartPreviousClose": 100,
                            "gmtoffset": 0,
                            "exchangeTimezoneName": "UTC"
                        },
                        "timestamp": [
                            1_764_547_200,
                            1_764_633_600,
                            1_764_720_000,
                            1_764_806_400,
                            1_764_892_800
                        ],
                        "indicators": {
                            "quote": [{
                                "open": [100, 100, 100, 100, 100],
                                "high": [101, 101, 101, 101, 101],
                                "low": [99, 99, 99, 99, 99],
                                "close": [100, 100, 100, 100, 100],
                                "volume": [1000, 1000, 1000, 1000, 1000]
                            }]
                        }
                    }],
                    "error": null
                }
            })
            .to_string();
            return ("200 OK", body);
        }
        (
            "404 Not Found",
            r#"{"chart":{"result":null,"error":{"code":"Not Found"}}}"#.to_string(),
        )
    })
    .await;
    let server = StockWiseMcpServer::new(router_to(&dir, &url, &url, &url));

    // A succeeds; ZZZQX fails with "failed to fetch ... for AUTO:ZZZQX".
    // Substring matching hits the `A` in `AUTO:ZZZQX` and suggests A.NS instead.
    let err = call_err(
        &server,
        "run_backtest",
        json!({ "strategy": "sma-cross", "symbols": "A,ZZZQX" }),
    )
    .await;
    assert_eq!(err.code, "not_found", "{err}");
    assert!(
        err.message.ends_with(
            "(did you mean ZZZQX.NS (Example Unknown Co), ZZZQX.BO (Example Unknown Co)?)"
        ),
        "{err}"
    );
    let queries = seen_queries.lock().unwrap().clone();
    assert!(
        queries.iter().any(|q| q.contains("q=ZZZQX")),
        "expected Yahoo search for ZZZQX, got {queries:?}"
    );
    assert!(
        !queries.iter().any(|q| q.contains("q=A&")),
        "must not search Yahoo for A, got {queries:?}"
    );

    // Also verify the built-in table path when A precedes an unknown symbol.
    let table_err = call_err(
        &server,
        "run_backtest",
        json!({ "strategy": "sma-cross", "symbols": "A,HDFC" }),
    )
    .await;
    assert_eq!(table_err.code, "not_found", "{table_err}");
    assert!(
        table_err
            .message
            .ends_with("(did you mean HDFCBANK.NS, HDFCLIFE.NS, HDFCAMC.NS?)"),
        "{table_err}"
    );
}

#[tokio::test]
async fn paper_orders_never_pick_a_match_and_save_nothing() {
    let dir = TempDir::new();
    let suzlon = r#"{"quotes":[
        {"symbol":"SUZLON.NS","shortname":"Suzlon Energy","quoteType":"EQUITY"},
        {"symbol":"SUZLON.BO","shortname":"Suzlon Energy","quoteType":"EQUITY"}]}"#;
    let (url, _) = local_server(move |path| {
        if path.starts_with("/v1/finance/search") {
            return ("200 OK", suzlon.to_string());
        }
        (
            "404 Not Found",
            r#"{"chart":{"result":null,"error":{"code":"Not Found"}}}"#.to_string(),
        )
    })
    .await;
    let server = StockWiseMcpServer::new(router_to(&dir, &url, &url, &url));

    for tool in ["preview_order", "place_paper_order"] {
        for (symbol, want) in [
            (
                "HDFC",
                "(did you mean HDFCBANK.NS, HDFCLIFE.NS, HDFCAMC.NS?)",
            ),
            ("HDFCBANK", "(did you mean HDFCBANK.NS?)"),
            (
                "SUZLON",
                "(did you mean SUZLON.NS (Suzlon Energy), SUZLON.BO (Suzlon Energy)?)",
            ),
            (
                "Tata Motors",
                "(did you mean TMPV.NS (passenger), TMCV.NS (commercial)?)",
            ),
        ] {
            let err = call_err(
                &server,
                tool,
                json!({ "side": "buy", "symbol": symbol, "qty": "1" }),
            )
            .await;
            assert!(err.message.ends_with(want), "{tool} {symbol}: {err}");
        }
    }
    assert!(
        !dir.0.join("paper.db").exists(),
        "no paper ledger may be created when an order symbol is ambiguous or unknown"
    );

    // Offline paper order with an unknown symbol still refuses without picking a match.
    let offline_server = StockWiseMcpServer::new(offline(&dir));
    let err = call_err(
        &offline_server,
        "place_paper_order",
        json!({ "side": "buy", "symbol": "HDFCBANK", "qty": "1" }),
    )
    .await;
    assert!(
        err.message.ends_with("(did you mean HDFCBANK.NS?)"),
        "{err}"
    );
    assert!(!dir.0.join("paper.db").exists());
}

#[cfg(feature = "personal")]
#[tokio::test]
async fn find_symbol_surfaces_amfi_hits_alongside_five_yahoo_hits_and_reports_yahoo_errors() {
    let dir = TempDir::new();
    let yahoo_body = json!({
        "quotes": [
            {"symbol": "AXISBANK.NS", "shortname": "Axis Bank", "exchDisp": "NSE", "quoteType": "EQUITY"},
            {"symbol": "AXISBANK.BO", "shortname": "Axis Bank BSE", "exchDisp": "BSE", "quoteType": "EQUITY"},
            {"symbol": "AXISCETF.NS", "shortname": "Axis ETF", "exchDisp": "NSE", "quoteType": "ETF"},
            {"symbol": "AXISGOLD.NS", "shortname": "Axis Gold", "exchDisp": "NSE", "quoteType": "ETF"},
            {"symbol": "AXISNIFTY.NS", "shortname": "Axis Nifty", "exchDisp": "NSE", "quoteType": "ETF"},
            {"symbol": "AXISTECH.NS", "shortname": "Axis Tech", "exchDisp": "NSE", "quoteType": "ETF"}
        ]
    })
    .to_string();
    let amfi_body = "\
Scheme Code;ISIN Div Payout/ ISIN Growth;ISIN Div Reinvestment;Scheme Name;Net Asset Value;Date\r\n\
120503;INF846K01EW2;-;Axis ELSS Tax Saver Fund - Direct Plan - Growth;105.4321;31-Dec-2026\r\n\
120502;INF846K01EX0;-;Axis ELSS Tax Saver Fund - Direct Plan - IDCW;32.1500;31-Dec-2026\r\n"
        .to_string();
    let (yahoo_url, _) = local_server(move |_| ("200 OK", yahoo_body.clone())).await;
    let (amfi_url, _) = local_server(move |_| ("200 OK", amfi_body.clone())).await;
    let router = KeylessRouter::from_feeds(
        BinanceFeed::with_base_url(&yahoo_url).unwrap(),
        CoinbaseFeed::with_base_url(&yahoo_url).unwrap(),
        YahooFeed::with_base_url(&yahoo_url).unwrap(),
    )
    .with_amfi(stockwise_venues::AmfiFeed::with_url(format!("{amfi_url}/NAVAll.txt")).unwrap());
    let server = StockWiseMcpServer::new(McpContext {
        router: Some(router),
        ..offline(&dir)
    });

    let out = call_ok(&server, "find_symbol", json!({ "query": "axis" })).await;
    assert_eq!(out["count"], 5, "{out}");
    let symbols: Vec<&str> = out["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["symbol"].as_str().unwrap())
        .collect();
    assert!(symbols.contains(&"AMFI:120503"), "{symbols:?}");
    let tool = all_tools()
        .into_iter()
        .find(|t| t.name == "find_symbol")
        .unwrap();
    assert!(
        tool.description.as_deref().unwrap_or("").contains("AMFI"),
        "{:?}",
        tool.description
    );

    // When Yahoo fails but AMFI returns hits, surface the Yahoo failure in `note`.
    let (bad_yahoo_url, _) =
        local_server(|_| ("500 Internal Server Error", "{}".to_string())).await;
    let err_router = KeylessRouter::from_feeds(
        BinanceFeed::with_base_url(&bad_yahoo_url).unwrap(),
        CoinbaseFeed::with_base_url(&bad_yahoo_url).unwrap(),
        YahooFeed::with_base_url(&bad_yahoo_url).unwrap(),
    )
    .with_amfi(stockwise_venues::AmfiFeed::with_url(format!("{amfi_url}/NAVAll.txt")).unwrap());
    let err_server = StockWiseMcpServer::new(McpContext {
        router: Some(err_router),
        ..offline(&dir)
    });
    let out = call_ok(&err_server, "find_symbol", json!({ "query": "axis elss" })).await;
    assert_eq!(out["matches"][0]["symbol"], "AMFI:120503", "{out}");
    let note = out["note"].as_str().unwrap_or("");
    assert!(note.contains("Yahoo Finance search failed"), "{note}");
}
