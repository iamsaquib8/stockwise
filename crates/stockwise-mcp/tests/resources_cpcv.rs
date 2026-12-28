//! `run_backtest` cross-validation and the read-only resources, over offline data.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use stockwise_engine::{CostModel, PaperBackplane, ReplayConfig, resolve_strategy_spec, run_cpcv};
use stockwise_mcp::{McpContext, StockWiseMcpServer};
use stockwise_types::{
    Bar, Currency, InstrumentId, MarketEvent, Money, OrderIntent, OrderType, Price, Qty,
    RiskLimits, Side, TimeInForce,
};
use stockwise_vault::{SegmentKind, Vault};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("stockwise-mcp-{tag}-{}", std::process::id()));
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

fn ctx(dir: &TempDir) -> McpContext {
    McpContext {
        vault_dir: dir.0.join("vault"),
        paper_db_path: dir.0.join("ledger").join("paper.db"),
        default_currency: Currency::USD,
        starting_cash: Default::default(),
        charges: stockwise_engine::PriceList::default(),
        risk_limits: RiskLimits {
            max_order_notional: dec!(50000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(10000),
            kill_switch_armed: false,
        },
        risk_source: None,
        test_log: None,
        allow_short: false,
        max_drawdown_pct: None,
        router: None,
    }
}

/// Oscillating daily bars, so every parameter set trades.
fn seed(ctx: &McpContext, symbol: &str, count: i64) -> Vec<Bar> {
    const DAY_NS: i64 = 86_400_000_000_000;
    let instrument: InstrumentId = symbol.parse().unwrap();
    let bars: Vec<Bar> = (0..count)
        .map(|i| {
            let wave = (i as f64 / 9.0).sin() * 12.0 + i as f64 * 0.05;
            let p = Decimal::from(100) + Decimal::from((wave * 100.0) as i64) / dec!(100);
            Bar {
                instrument: instrument.clone(),
                open_ts_ns: i * DAY_NS,
                close_ts_ns: i * DAY_NS,
                open: Price::try_new(p).unwrap(),
                high: Price::try_new(p + dec!(1)).unwrap(),
                low: Price::try_new(p - dec!(1)).unwrap(),
                close: Price::try_new(p).unwrap(),
                volume: dec!(100),
            }
        })
        .collect();
    Vault::open(&ctx.vault_dir)
        .unwrap()
        .write_bars(&instrument, SegmentKind::Bars1d, &bars)
        .unwrap();
    bars
}

fn args(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap()
}

#[tokio::test]
async fn run_backtest_cpcv_returns_the_engine_report_or_refuses() {
    let dir = TempDir::new("cpcv");
    let ctx = ctx(&dir);
    let bars = seed(&ctx, "AAPL", 300);
    seed(&ctx, "MSFT", 60);
    let server = StockWiseMcpServer::new(ctx.clone());
    let run = async |extra: Value| {
        let mut a = args(json!({ "strategy": "sma-cross", "symbol": "AAPL", "qty": "5" }));
        a.extend(args(extra));
        server.dispatch_tool("run_backtest", &a).await
    };

    let out = run(json!({ "cpcv": true })).await.unwrap();
    let events: Vec<_> = bars.into_iter().map(MarketEvent::Bar).collect();
    // The first 30 bars get the slow average ready.
    let (earlier, tested) = events.split_at(30);
    let expected = run_cpcv(
        &resolve_strategy_spec("sma-cross", Qty::new(dec!(5))).unwrap(),
        earlier,
        tested,
        &ReplayConfig {
            initial_cash: Money::new(dec!(100000), Currency::USD),
            cost_model: CostModel::for_instrument(&"AAPL".parse().unwrap()),
            risk_limits: ctx.risk_limits,
            allow_short: false,
            fill_timing: stockwise_engine::FillTiming::default(),
            fill_model: stockwise_engine::FillModel::default(),
            dividends: Default::default(),
        },
    )
    .unwrap();
    assert_eq!(out["cpcv"], serde_json::to_value(expected).unwrap());

    assert!(run(json!({})).await.unwrap()["cpcv"].is_null());

    let short = run(json!({ "cpcv": true, "symbol": "MSFT" })).await;
    let short = format!("{:?}", short.unwrap_err());
    assert!(short.contains("cross-validation failed") && short.contains("needs at least"));

    assert!(run(json!({ "cpcv": "true" })).await.is_err());
}

/// Send `requests` to a fresh server over the real JSON-RPC protocol.
async fn rpc(ctx: McpContext, requests: &[(&str, Value)]) -> Vec<Value> {
    let (client, server) = tokio::io::duplex(1 << 16);
    tokio::spawn(async move {
        let running = rmcp::serve_server(StockWiseMcpServer::new(ctx), tokio::io::split(server))
            .await
            .unwrap();
        running.waiting().await.unwrap();
    });
    let (read, mut write) = tokio::io::split(client);
    let mut lines = BufReader::new(read).lines();
    let init = (
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "0" },
        }),
    );
    let mut responses = Vec::new();
    for (id, (method, params)) in std::iter::once(&init).chain(requests).enumerate() {
        let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        write
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let line = lines.next_line().await.unwrap().unwrap();
        responses.push(serde_json::from_str(&line).unwrap());
        if id == 0 {
            let ready = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
            write
                .write_all(format!("{ready}\n").as_bytes())
                .await
                .unwrap();
        }
    }
    responses
}

fn body(response: &Value) -> Value {
    let content = &response["result"]["contents"][0];
    assert_eq!(content["mimeType"], "application/json", "{response}");
    serde_json::from_str(content["text"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn resources_are_read_only_and_never_create_the_ledger() {
    let dir = TempDir::new("resources");
    let ctx = ctx(&dir);
    let read = |uri: &str| ("resources/read", json!({ "uri": uri }));
    let requests = [
        ("resources/list", json!({})),
        read("stockwise://risk/state"),
        read("stockwise://paper/positions"),
        read("stockwise://paper/fills"),
    ];

    let out = rpc(ctx.clone(), &requests).await;
    assert_eq!(
        out[0]["result"]["capabilities"]["resources"],
        json!({ "subscribe": true })
    );
    let uris: Vec<&str> = out[1]["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["uri"].as_str().unwrap())
        .collect();
    assert_eq!(
        uris,
        [
            "stockwise://risk/state",
            "stockwise://paper/positions",
            "stockwise://streams/quotes",
            "stockwise://engine/runs",
        ]
    );
    let risk = body(&out[2]);
    assert_eq!(risk["limits"]["kill_switch_armed"], false);
    assert_eq!(risk["limits"]["max_order_notional"], "50000");
    let empty = body(&out[3]);
    assert_eq!(empty["ledger_exists"], false);
    assert_eq!(empty["positions"], json!([]));
    assert!(
        out[4]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unknown resource")
    );
    let server = StockWiseMcpServer::new(ctx.clone());
    let no_args = serde_json::Map::new();
    let fills = server.dispatch_tool("get_paper_fills", &no_args).await;
    let fills = fills.unwrap();
    assert_eq!(fills["ledger_exists"], false);
    assert_eq!(fills["fills"], json!([]));
    assert!(!ctx.paper_db_path.parent().unwrap().exists());

    let mut paper = PaperBackplane::open(&ctx.paper_db_path).unwrap();
    paper
        .deposit(Money::new(dec!(1000), Currency::USD))
        .unwrap();
    let buy = OrderIntent::Submit {
        client_order_id: "seeded".into(),
        instrument: "AAPL".parse().unwrap(),
        side: Side::Buy,
        qty: Qty::new(dec!(1)),
        order_type: OrderType::Market,
        tif: TimeInForce::Day,
    };
    paper
        .execute_order(
            &buy,
            Price::try_new(dec!(100)).unwrap(),
            Currency::USD,
            &CostModel::none(),
            &ctx.risk_limits,
        )
        .unwrap();
    drop(paper);
    let fills = server.dispatch_tool("get_paper_fills", &no_args).await;
    let fills = fills.unwrap();
    assert_eq!(fills["ledger_exists"], true);
    assert_eq!(fills["count"], 1);

    let mut armed = ctx;
    armed.risk_limits.kill_switch_armed = true;
    let out = rpc(armed, &requests[1..3]).await;
    assert_eq!(body(&out[1])["limits"]["kill_switch_armed"], true);
    let filled = body(&out[2]);
    assert_eq!(filled["ledger_exists"], true);
    assert_eq!(filled["positions"].as_array().unwrap().len(), 1);
    assert_eq!(filled["cash_balances"].as_array().unwrap().len(), 1);
}
