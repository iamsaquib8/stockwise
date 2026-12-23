//! What the assistant is told about a backtest and about strategies.

use rust_decimal_macros::dec;
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use stockwise_mcp::{McpContext, StockWiseMcpServer};
use stockwise_types::{Bar, Currency, InstrumentId, Price, RiskLimits};
use stockwise_vault::{SegmentKind, Vault};

const DAY: i64 = 86_400 * 1_000_000_000;

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("sw-reports-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn server(dir: &TempDir) -> StockWiseMcpServer {
    StockWiseMcpServer::new(McpContext {
        vault_dir: dir.0.join("vault"),
        paper_db_path: dir.0.join("paper.db"),
        default_currency: Currency::USD,
        risk_limits: RiskLimits {
            max_order_notional: dec!(100000),
            max_position_weight_pct: dec!(25),
            max_daily_loss: dec!(5000),
            kill_switch_armed: false,
        },
        allow_short: false,
        router: None,
    })
}

async fn call(s: &StockWiseMcpServer, tool: &str, args: Value) -> Value {
    let args: Map<String, Value> = args.as_object().cloned().unwrap();
    s.dispatch_tool(tool, &args).await.unwrap()
}

#[tokio::test]
async fn a_signal_too_small_for_a_share_is_explained() {
    let dir = TempDir::new("small");
    let id: InstrumentId = "MRF.NS".parse().unwrap();
    let price = Price::try_new(dec!(130000)).unwrap();
    let bars: Vec<Bar> = (1..8)
        .map(|d| Bar {
            instrument: id.clone(),
            open_ts_ns: d * DAY,
            close_ts_ns: d * DAY + DAY / 4,
            open: price,
            high: price,
            low: price,
            close: price,
            volume: dec!(1000),
        })
        .collect();
    Vault::open(&dir.0.join("vault"))
        .unwrap()
        .write_bars(&id, SegmentKind::Bars1d, &bars)
        .unwrap();
    let file = dir.0.join("quarter.toml");
    std::fs::write(
        &file,
        "name='r'\nkind='rules'\nsize='25%'\nentry=['close > 1']\nexit=['close < 1']\n",
    )
    .unwrap();

    let args = json!({ "strategy": file.to_str().unwrap(), "symbol": "MRF.NS" });
    let report = call(&server(&dir), "run_backtest", args).await;

    let why = report["no_trades_reason"].as_str().unwrap();
    assert!(why.contains("a buy signal gave no order"), "{why}");
    assert_eq!(report["warnings"][0], why);
}
