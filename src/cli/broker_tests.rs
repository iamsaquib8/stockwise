//! Quotes and holdings from an imitation of an OpenAlgo server on this computer. Its answers are made up in
//! the shape of OpenAlgo's public documentation.

use super::*;
use crate::cli::portfolio;
use crate::cli::runtime::{finalize_watch, watch_rows};
use chrono::Utc;
use rust_decimal_macros::dec;
use std::sync::Mutex;
use stockwise_venues::{
    BinanceFeed, CoinbaseFeed, MarketFeed, MemoryKeyring, YahooFeed, venue_account_key,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const KEY: &str = "made-up-key-123";
/// Nothing listens there.
const GONE: &str = "http://127.0.0.1:1";

/// The requests that a server got: path and body.
type Seen = Arc<Mutex<Vec<(String, String)>>>;

async fn server(reply: impl Fn(&str, &str) -> (u16, Value) + Send + 'static) -> (String, Seen) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Seen::default();
    let kept = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut raw = Vec::new();
            let (path, body) = loop {
                let mut chunk = [0_u8; 4096];
                let read = socket.read(&mut chunk).await.unwrap_or(0);
                raw.extend_from_slice(&chunk[..read]);
                let text = String::from_utf8_lossy(&raw).into_owned();
                let Some((head, body)) = text.split_once("\r\n\r\n") else {
                    continue;
                };
                let length = head.lines().find_map(|l| {
                    let l = l.to_ascii_lowercase();
                    l.strip_prefix("content-length:")?
                        .trim()
                        .parse::<usize>()
                        .ok()
                });
                if read == 0 || body.len() >= length.unwrap_or(0) {
                    let path = head.split_whitespace().nth(1).unwrap_or_default();
                    break (path.to_string(), body.to_string());
                }
            };
            let (status, answer) = reply(&path, &body);
            kept.lock().unwrap().push((path, body));
            let answer = answer.to_string();
            let answer = format!(
                "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                answer.len()
            );
            let _ = socket.write_all(answer.as_bytes()).await;
        }
    });
    (url, seen)
}

/// OpenAlgo with a price of 1234.5 for everything and two holdings.
fn openalgo_server(path: &str, _: &str) -> (u16, Value) {
    let data = match path {
        "/api/v1/quotes" => json!({
            "ltp": 1234.5, "prev_close": 1200, "bid": 1234, "ask": 1235, "open": 1210,
            "high": 1240, "low": 1205, "volume": 100, "oi": 0
        }),
        "/api/v1/holdings" => json!({ "holdings": [
            { "symbol": "ZZTEST", "exchange": "NSE", "product": "CNC", "quantity": 7, "pnl": 1, "pnlpercent": 1 },
            { "symbol": "ZZTEST", "exchange": "NSE", "product": "MIS", "quantity": 1, "pnl": 1, "pnlpercent": 1 },
            { "symbol": "ZZOTHER", "exchange": "BSE", "product": "CNC", "quantity": 2, "pnl": 1, "pnlpercent": 1 }
        ], "statistics": {} }),
        _ => panic!("asked for {path}"),
    };
    (200, json!({ "status": "success", "data": data }))
}

fn logged_out(_: &str, _: &str) -> (u16, Value) {
    (
        403,
        json!({ "status": "error", "message": "Invalid openalgo apikey" }),
    )
}

/// Yahoo with a price of 1111 for everything.
fn yahoo(_: &str, _: &str) -> (u16, Value) {
    let meta = json!({
        "currency": "INR", "regularMarketPrice": 1111, "previousClose": 1100,
        "regularMarketTime": Utc::now().timestamp() - 60,
    });
    (
        200,
        json!({ "chart": { "result": [{ "meta": meta }], "error": null } }),
    )
}

fn settings(url: &str) -> WorkspaceConfig {
    WorkspaceConfig::load_from_str(&format!(
        "currency = \"INR\"\nquotes = \"openalgo\"\n[brokers.openalgo]\nurl = \"{url}\"\nholdings = true"
    ))
    .unwrap()
}

/// With a login that was saved for `url`.
fn keyring(url: &str) -> MemoryKeyring {
    let keyring = MemoryKeyring::new();
    let login = json!({ "api_key": KEY, "url": url }).to_string();
    keyring.set(&venue_account_key("openalgo"), &login).unwrap();
    keyring
}

fn free(yahoo: &str) -> KeylessRouter {
    KeylessRouter::from_feeds(
        BinanceFeed::with_base_url(GONE).unwrap(),
        CoinbaseFeed::with_base_url(GONE).unwrap(),
        YahooFeed::with_base_url(yahoo).unwrap(),
    )
}

fn with_broker(yahoo: &str, broker: &str) -> KeylessRouter {
    let opened = super::server(&settings(broker), &keyring(broker));
    free(yahoo).with_broker(Arc::new(BrokerQuotes::new(opened)))
}

fn ids(symbols: &[&str]) -> Vec<InstrumentId> {
    symbols.iter().map(|s| s.parse().unwrap()).collect()
}

#[tokio::test]
async fn watch_shows_the_last_price_of_the_broker() {
    let (url, seen) = server(openalgo_server).await;
    // No free source answers, so the price can only be the broker's.
    let router = with_broker(GONE, &url);
    let fetched = watch_rows(&router, &ids(&["RELIANCE.NS"]), None)
        .await
        .unwrap();
    let (rows, errors) = (fetched.rows, fetched.errors);
    assert!(errors.is_empty(), "{errors:?}");
    let row = serde_json::to_value(&rows[0]).unwrap();
    assert_eq!(row["last"], "1234.5");
    assert_eq!(row["prev_close"], "1200");
    assert_eq!(row["source"], "openalgo");
    assert_eq!(row["currency"], "INR");
    assert!(
        row["time"].is_string() && row.get("source_note").is_none(),
        "{row}"
    );

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "/api/v1/quotes");
    let body: Value = serde_json::from_str(&seen[0].1).unwrap();
    assert_eq!(
        (&body["symbol"], &body["exchange"]),
        (&json!("RELIANCE"), &json!("NSE"))
    );
}

#[tokio::test]
async fn an_expired_login_is_told_and_the_free_source_is_used() {
    let (broker, asked) = server(logged_out).await;
    let (yahoo, _) = server(yahoo).await;
    let router = with_broker(&yahoo, &broker);
    let fetched = watch_rows(&router, &ids(&["RELIANCE.NS", "INFY.NS"]), None)
        .await
        .unwrap();
    let (rows, errors) = (fetched.rows, fetched.errors);
    assert!(errors.is_empty(), "{errors:?}");
    for row in &rows {
        assert_eq!(
            (row.last.as_deref(), row.source.as_str()),
            (Some("1111"), "yahoo")
        );
        let note = row.source_note.as_deref().unwrap();
        assert!(
            note.contains("sign in to the broker in OpenAlgo again"),
            "{note}"
        );
        assert!(note.ends_with("This price is from Yahoo Finance"), "{note}");
        assert!(!note.contains(KEY), "{note}");
    }
    // The second share did not ask a server that had just refused.
    assert_eq!(asked.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn without_a_server_or_a_key_the_free_source_is_used() {
    let (yahoo, _) = server(yahoo).await;
    let away = with_broker(&yahoo, GONE);
    let rows = watch_rows(&away, &ids(&["INFY.NS"]), None)
        .await
        .unwrap()
        .rows;
    assert_eq!(rows[0].source, "yahoo");
    let note = rows[0].source_note.as_deref().unwrap();
    assert!(note.starts_with("OpenAlgo could not be reached."), "{note}");

    let opened = super::server(&settings(GONE), &MemoryKeyring::new());
    let why = opened.as_ref().unwrap_err().clone();
    assert!(why.contains("stockwise venue login openalgo"), "{why}");
    let router = free(&yahoo).with_broker(Arc::new(BrokerQuotes::new(opened)));
    let rows = watch_rows(&router, &ids(&["INFY.NS"]), None)
        .await
        .unwrap()
        .rows;
    assert_eq!(rows[0].source, "yahoo");
    assert!(rows[0].source_note.as_deref().unwrap().starts_with(&why));
}

#[tokio::test]
async fn the_broker_is_asked_for_indian_shares_only_and_never_for_an_order() {
    let (broker, asked) = server(openalgo_server).await;
    let (yahoo, _) = server(yahoo).await;
    let router = with_broker(&yahoo, &broker);
    for symbol in ["AAPL", "^NSEI", "VOD.L"] {
        let quoted = router
            .fetch_quote_and_source(&ids(&[symbol])[0])
            .await
            .unwrap();
        assert_eq!(
            (quoted.source.as_str(), quoted.note),
            ("yahoo", None),
            "{symbol}"
        );
    }
    // What orders, `run`, the desk and the MCP server call.
    let infy = &ids(&["INFY.NS"])[0];
    assert_eq!(
        router.fetch_quote(infy).await.unwrap().last.as_decimal(),
        dec!(1111)
    );
    let (tick, _) = router.fetch_quote_with_prev_close(infy).await.unwrap();
    assert_eq!(tick.last.as_decimal(), dec!(1111));
    assert!(asked.lock().unwrap().is_empty());
    assert!(KeylessRouter::new().unwrap().broker().is_none());
}

#[tokio::test]
async fn the_limit_of_the_server_is_kept() {
    let (url, seen) = server(openalgo_server).await;
    let router = Arc::new(with_broker(GONE, &url));
    let names: Vec<String> = (0..9).map(|n| format!("ZZ{n}.NS")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let began = Instant::now();
    let quotes = statusbar::fetch_all(&router, &ids(&names)).await;
    assert!(
        quotes
            .iter()
            .all(|q| q.as_ref().unwrap().source == "openalgo")
    );
    // Eight pauses between nine requests: at most eight a second.
    assert!(
        began.elapsed() >= Duration::from_millis(990),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(seen.lock().unwrap().len(), 9);

    // One "too many" is enough.
    let (busy, asked) = server(|_, _| (429, json!({ "message": "10 per 1 second" }))).await;
    let (yahoo, _) = server(yahoo).await;
    let router = with_broker(&yahoo, &busy);
    let rows = watch_rows(&router, &ids(&["INFY.NS", "TCS.NS", "LT.NS"]), None)
        .await
        .unwrap()
        .rows;
    assert!(
        rows.iter()
            .all(|r| r.source == "yahoo" && r.source_note.is_some())
    );
    assert_eq!(asked.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn watch_keeps_bse_listing_warning_separate_from_fetch_errors() {
    let (yahoo_url, _) = server(|path, _| {
        if path.contains("FAIL.NS") {
            return (500, json!({ "error": "boom" }));
        }
        yahoo(path, "")
    })
    .await;
    let router = free(&yahoo_url);

    // Valid BSE symbol alone: live row retained, no fetch errors, BSE warning emitted.
    let single_ids = ids(&["500325.BO"]);
    let mut single = watch_rows(&router, &single_ids, None).await.unwrap();
    assert!(single.errors.is_empty(), "{:?}", single.errors);
    assert!(single.first_error.is_none());
    assert_eq!(single.warnings.len(), 1, "{:?}", single.warnings);
    assert!(
        single.warnings[0].contains("500325.BO"),
        "{:?}",
        single.warnings
    );

    let (all_failed, warnings) = finalize_watch(
        single_ids.len(),
        &mut single.rows,
        &mut single.errors,
        single.warnings,
        None,
    );
    assert!(!all_failed);
    assert_eq!(single.rows.len(), 1);
    assert_eq!(single.rows[0].last.as_deref(), Some("1111"));
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("BSE numeric scrip code"),
        "{warnings:?}"
    );

    // Valid BSE symbol + failing symbol: valid row retained, error reported, warning preserved,
    // and NOT treated as all_failed.
    let mixed_ids = ids(&["500325.BO", "FAIL.NS"]);
    let mut mixed = watch_rows(&router, &mixed_ids, None).await.unwrap();
    assert_eq!(mixed.errors.len(), 1, "{:?}", mixed.errors);
    assert_eq!(mixed.warnings.len(), 1, "{:?}", mixed.warnings);
    assert!(mixed.first_error.is_some());

    let (all_failed, warnings) = finalize_watch(
        mixed_ids.len(),
        &mut mixed.rows,
        &mut mixed.errors,
        mixed.warnings,
        None,
    );
    assert!(!all_failed);
    assert_eq!(mixed.rows.len(), 2);
    assert_eq!(mixed.rows[0].last.as_deref(), Some("1111"));
    assert!(mixed.rows[1].error.is_some());
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(
        warnings.iter().any(|w| w.contains("FAIL.NS")),
        "{warnings:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("500325.BO") && w.contains("BSE numeric scrip code")),
        "{warnings:?}"
    );
}

#[tokio::test]
async fn holdings_are_read_only_when_the_settings_turn_them_on() {
    let (url, seen) = server(openalgo_server).await;
    let mut cfg = settings(&url);
    cfg.broker_holdings = false;
    assert_eq!(quantities_with(&cfg, &keyring(&url)).await, None);
    assert!(seen.lock().unwrap().is_empty());
    cfg.broker_holdings = true;
    let held = quantities_with(&cfg, &keyring(&url))
        .await
        .unwrap()
        .1
        .unwrap();
    let want = [("ZZOTHER.BO", dec!(2)), ("ZZTEST.NS", dec!(8))];
    let shown: Vec<_> = held.iter().map(|(id, qty)| (id.symbol(), *qty)).collect();
    assert_eq!(shown, want);
    assert_eq!(seen.lock().unwrap().len(), 1);
}

async fn held() -> Held {
    let (url, _) = server(openalgo_server).await;
    let quantities = quantities_with(&settings(&url), &keyring(&url)).await;
    let now = Utc::now().timestamp();
    priced(quantities.unwrap().1.unwrap(), with_broker(GONE, &url), now).await
}

#[tokio::test]
async fn holdings_of_the_broker_are_named_and_apart() {
    let held = held().await;
    // 10 shares at 1234.5, up from 1200.
    assert_eq!(held.total(), (dec!(12345.0), Some(dec!(345.0)), 0));
    let text = held.table(&Utc);
    for part in [
        "Holdings at your broker, from OpenAlgo\n",
        "ZZTEST.NS",
        "Total at OpenAlgo: value 12345.00  today +345.00",
        "Prices: OpenAlgo, ",
        "Not saved, and not in the totals of your own holdings.",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(text.lines().all(|l| l.chars().count() <= 85), "{text}");
    let json = held.json();
    assert_eq!(json["source"], "openalgo");
    assert_eq!(json["error"], Value::Null);
    assert_eq!(json["holdings"][1]["quantity"], "8");
    assert_eq!(json["holdings"][1]["source"], "openalgo");
    // 2 and 8 shares at one price, of what the broker holds alone.
    assert_eq!(json["holdings"][0]["pct_of_total"], "20");
    assert!(text.contains("   80.0% "), "{text}");

    let refused = Held {
        source: "openalgo".into(),
        name: "OpenAlgo".into(),
        shares: Err("no".into()),
        overlap_warning: None,
    };
    assert!(refused.table(&Utc).ends_with("Not shown: no."));
    assert_eq!(refused.json()["value"], Value::Null);
}

/// Every file below `folder` that has `text` in its name or its content.
fn files_with(folder: &std::path::Path, text: &str) -> Vec<std::path::PathBuf> {
    let (mut open, mut found) = (vec![folder.to_path_buf()], Vec::new());
    while let Some(folder) = open.pop() {
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let path = entry.path();
            let name = path.to_string_lossy().contains(text);
            if path.is_dir() {
                open.push(path);
                continue;
            }
            let content = match std::fs::read(&path) {
                Ok(content) => content,
                // Other tests use the folder at the same time.
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => panic!("{}: {err}", path.display()),
            };
            if name || String::from_utf8_lossy(&content).contains(text) {
                found.push(path);
            }
        }
    }
    found
}

#[tokio::test]
async fn holdings_of_the_broker_are_not_saved_or_added_to_the_users_own() {
    let held = held().await;
    assert!(held.table(&Utc).contains("ZZTEST"));
    // The folder that every command of this test program saves in. Only there could they turn up, so this
    // test cannot have one of its own.
    let folder = crate::cli::paper::db_path();
    assert_eq!(
        files_with(folder.parent().unwrap(), "ZZTEST"),
        [""; 0].map(std::path::PathBuf::from)
    );
    // The settings that turn them on have no lots, and still none.
    let cfg = settings(GONE);
    assert!(cfg.lots.is_empty() && portfolio::declared_positions(&cfg).is_empty());
}

#[tokio::test]
async fn zerodha_live_holdings_and_double_counting_guard_work() {
    let dir = std::env::temp_dir().join(format!("stockwise-z-overlap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("zerodha.json"),
        json!({ "format": 1, "broker": "zerodha", "as_of": "2027-01-01", "holdings": [], "left_out": [] })
            .to_string(),
    )
    .unwrap();

    let today = chrono::NaiveDate::from_ymd_opt(2027, 1, 3).unwrap();
    let banner = zerodha_overlap_banner(&dir, today).unwrap();
    assert!(
        banner.contains("as of 2027-01-01, 2 day(s) ago"),
        "{banner}"
    );
    assert!(banner.contains("NOT double-counted"), "{banner}");

    let held = Held {
        source: "zerodha".into(),
        name: "Zerodha".into(),
        shares: Ok(vec![Share {
            id: "INFY.NS".parse().unwrap(),
            qty: dec!(10),
            last: Some(dec!(1500)),
            prev: Some(dec!(1480)),
            price: Some(("yahoo".into(), 1_798_000_000 * 1_000_000_000)),
        }]),
        overlap_warning: Some(banner.clone()),
    };
    let text = held.table(&Utc);
    assert!(
        text.contains("Holdings at your broker, from Zerodha"),
        "{text}"
    );
    assert!(text.contains(&banner), "{text}");
    assert!(text.contains("Read from Zerodha. Not saved"), "{text}");
    assert_eq!(held.json()["source"], "zerodha");
    assert_eq!(held.json()["overlap_warning"], banner);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn config_parses_zerodha_holdings_flag() {
    let cfg = WorkspaceConfig::load_from_str("[brokers.zerodha]\nholdings = true\n").unwrap();
    assert!(cfg.zerodha_holdings);
    assert!(!cfg.broker_holdings);
}

#[test]
fn mcp_excludes_zerodha_live_holdings_mf_gtt_and_credentials() {
    let tools = stockwise_mcp::server::all_tools();
    for forbidden in [
        "zerodha",
        "kite",
        "mf_holding",
        "mf_sip",
        "gtt",
        "credential",
        "access_token",
        "api_secret",
    ] {
        for tool in &tools {
            let name = tool.name.to_ascii_lowercase();
            assert!(
                !name.contains(forbidden),
                "MCP must not expose `{}` (matched `{forbidden}`)",
                tool.name
            );
            if let Some(desc) = &tool.description
                && forbidden != "credential"
            {
                let desc_lower = desc.to_ascii_lowercase();
                assert!(
                    !desc_lower.contains(forbidden),
                    "MCP tool `{}` description must not mention `{forbidden}`",
                    tool.name
                );
            }
        }
    }
}
