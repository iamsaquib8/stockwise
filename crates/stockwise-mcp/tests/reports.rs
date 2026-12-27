//! What the assistant is told about a backtest and about strategies.

use rust_decimal_macros::dec;
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use stockwise_engine::TomlStrategySpec;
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
        starting_cash: Default::default(),
        charges: stockwise_engine::PriceList::default(),
        risk_limits: RiskLimits {
            max_order_notional: dec!(100000),
            max_position_weight_pct: dec!(25),
            max_daily_loss: dec!(5000),
            kill_switch_armed: false,
        },
        risk_source: None,
        test_log: None,
        allow_short: false,
        max_drawdown_pct: None,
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

#[tokio::test]
async fn every_listed_strategy_example_is_accepted() {
    let dir = TempDir::new("examples");
    let list = call(&server(&dir), "list_strategies", json!({})).await;
    let schema = &list["toml_v2_schema"];
    let examples = schema["examples"].as_object().expect("examples");
    let symbols: Vec<InstrumentId> = ["AAPL", "MSFT", "NVDA", "AMZN"]
        .iter()
        .map(|s| s.parse().unwrap())
        .collect();
    let limits = RiskLimits {
        max_order_notional: dec!(100000),
        max_position_weight_pct: dec!(25),
        max_daily_loss: dec!(5000),
        kill_switch_armed: false,
    };
    for name in ["sma_cross", "rules", "sized_by_risk", "rebalance"] {
        let text = examples[name].as_str().expect(name);
        let spec = toml::from_str::<TomlStrategySpec>(text)
            .expect(name)
            .with_symbols(&symbols);
        spec.check_limits(&limits).expect(name);
        spec.build().expect(name);
    }
    let text = schema.to_string();
    for field in [
        "size",
        "risk_per_trade",
        "atr_stop_mult",
        "exit_after_bars",
        "stop_loss_pct",
        "take_profit_pct",
        "wait_after_exit",
        "max_positions",
        "of SYMBOL",
        "--symbols",
    ] {
        assert!(text.contains(field), "{field}");
    }
}

/// The test begins after a holiday on Monday and ends before one on Friday. The share and the index have the
/// same weeks. Without a connection nobody knows whether that Friday had trading, so its week is in neither.
#[tokio::test]
async fn a_weekly_test_and_its_index_cover_the_same_weeks_around_holidays() {
    let dir = TempDir::new("weeks");
    let vault = Vault::open(&dir.0.join("vault")).unwrap();
    // 5 January 2026 was a Monday. 19 January and 3 April were holidays in New York.
    let monday = 20_458;
    let holidays = [monday + 14, monday + 88];
    let days = (0..89).filter(|d| d % 7 < 5).map(|d| monday + d);
    let days: Vec<i64> = days.filter(|d| !holidays.contains(d)).collect();
    for (symbol, first) in [("AAPL", 100), ("^GSPC", 1000)] {
        let bars: Vec<Bar> = days
            .iter()
            .map(|day| {
                let open_ts_ns = day * DAY + 14 * DAY / 24 + DAY / 48;
                let price = Price::try_new((first + day - monday).into()).unwrap();
                Bar {
                    instrument: symbol.parse().unwrap(),
                    open_ts_ns,
                    close_ts_ns: open_ts_ns + 6 * DAY / 24,
                    open: price,
                    high: price,
                    low: price,
                    close: price,
                    volume: dec!(1000),
                }
            })
            .collect();
        let id = bars[0].instrument.clone();
        vault.write_bars(&id, SegmentKind::Bars1d, &bars).unwrap();
    }
    // It needs no earlier weeks.
    let file = dir.0.join("always.toml");
    let rules = "name='a'\nkind='rules'\norder_qty='1'\nentry=['close > 1']\nexit=['close < 1']\n";
    std::fs::write(&file, rules).unwrap();
    let args = json!({
        "strategy": file.to_str().unwrap(), "symbol": "AAPL", "resolution": "1w", "dividends": "off",
        "from": "2026-01-19", "to": "2026-04-05",
    });
    let report = call(&server(&dir), "run_backtest", args).await;
    // From the week of 20 January to that of 27 March.
    assert_eq!(report["bar_count"], 10, "{report:#}");
    let index = &report["index"];
    // Tuesday, 20 January to Friday, 27 March.
    let want = (1081.0 / 1015.0 - 1.0) * 100.0;
    let got = index["total_return_pct"].as_f64().unwrap();
    assert!(
        (got - want).abs() < 1e-6,
        "{got} {want} {}",
        report["index_note"]
    );
}
