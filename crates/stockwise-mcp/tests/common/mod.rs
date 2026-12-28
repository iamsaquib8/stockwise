//! A temporary folder, a Yahoo-shaped venue on localhost, and one-line tool calls.
#![allow(dead_code)]

use rust_decimal_macros::dec;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use stockwise_mcp::{McpContext, StockWiseMcpServer};
use stockwise_types::{Currency, RiskLimits};
use stockwise_venues::{BinanceFeed, CoinbaseFeed, KeylessRouter, YahooFeed};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new() -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("stockwise-mcp-it-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn offline(dir: &TempDir) -> McpContext {
    McpContext {
        vault_dir: dir.0.join("vault"),
        paper_db_path: dir.0.join("paper.db"),
        default_currency: Currency::USD,
        starting_cash: Default::default(),
        charges: stockwise_engine::PriceList::default(),
        risk_limits: RiskLimits {
            max_order_notional: dec!(100000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(5000),
            kill_switch_armed: false,
        },
        risk_source: None,
        test_log: None,
        allow_short: false,
        max_drawdown_pct: None,
        router: None,
    }
}

/// Wait when a new quarter of an hour is about to begin. A share can come back split with it, so a quote from
/// after that moment is not shown to an order until the next look, and a test of waiting orders would fail.
async fn clear_of_a_new_quarter() {
    let since = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs() % 900;
    if since >= 895 {
        tokio::time::sleep(std::time::Duration::from_secs(901 - since)).await;
    }
}

/// `chart` answers every request with the `result[0]` of a chart, or `None` for a 404.
pub async fn online(
    dir: &TempDir,
    chart: impl Fn(&str) -> Option<Value> + Send + Sync + 'static,
) -> McpContext {
    clear_of_a_new_quarter().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let chart = Arc::new(chart);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0_u8; 4096];
            let n = socket.read(&mut buf).await.unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]).into_owned();
            let path = request.split_whitespace().nth(1).unwrap_or("");
            let (status, body) = match chart(path) {
                Some(result) => (
                    "200 OK",
                    json!({ "chart": { "result": [result], "error": null } }).to_string(),
                ),
                None => (
                    "404 Not Found",
                    r#"{"chart":{"result":null,"error":{"code":"Not Found"}}}"#.to_string(),
                ),
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(reply.as_bytes()).await;
        }
    });
    let router = KeylessRouter::from_feeds(
        BinanceFeed::with_base_url(&url).unwrap(),
        CoinbaseFeed::with_base_url(&url).unwrap(),
        YahooFeed::with_base_url(&url).unwrap(),
    );
    McpContext {
        router: Some(router),
        ..offline(dir)
    }
}

/// A chart without bars, at `price`.
pub fn priced(price: i64) -> Value {
    json!({
        "meta": { "regularMarketPrice": price, "chartPreviousClose": price },
        "timestamp": [],
        "indicators": { "quote": [{ "open": [], "high": [], "low": [], "close": [], "volume": [] }] },
    })
}

pub async fn call(server: &StockWiseMcpServer, tool: &str, args: Value) -> Result<Value, String> {
    let args = args.as_object().cloned().unwrap();
    let out = server.dispatch_tool(tool, &args).await;
    out.map_err(|e| format!("{e:?}"))
}
