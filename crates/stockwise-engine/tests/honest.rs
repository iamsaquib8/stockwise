//! What a backtest must never get wrong: the arithmetic, and knowing the future.

use rust_decimal::Decimal;
use serde_json::Value;
use std::path::Path;
use stockwise_engine::{
    CostModel, FillTiming, ReplayConfig, ReplayResult, TomlStrategySpec, resolve_strategy_spec,
    run_replay,
};
use stockwise_types::{
    Bar, Currency, InstrumentId, MarketEvent, Money, Price, Qty, RiskLimits, Side,
};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
const HOUR_NS: i64 = 3_600 * 1_000_000_000;

/// The made-up prices of `data/hand_prices.csv` as daily bars of `symbol`, from day `skip` on.
fn prices(symbol: &str, skip: usize) -> Vec<MarketEvent> {
    let instrument: InstrumentId = symbol.parse().unwrap();
    let rows = include_str!("data/hand_prices.csv").lines().skip(1 + skip);
    rows.enumerate()
        .map(|(day, row)| {
            let cells: Vec<Decimal> = row.split(',').map(|c| c.parse().unwrap()).collect();
            let price = |i: usize| Price::try_new(cells[i]).unwrap();
            let open_ts_ns = day as i64 * DAY_NS + 4 * HOUR_NS;
            MarketEvent::Bar(Bar {
                instrument: instrument.clone(),
                open_ts_ns,
                close_ts_ns: open_ts_ns + 6 * HOUR_NS,
                open: price(1),
                high: price(2),
                low: price(3),
                close: price(4),
                volume: cells[5],
            })
        })
        .collect()
}

fn replay(spec: &TomlStrategySpec, events: &[MarketEvent]) -> ReplayResult {
    let cfg = ReplayConfig {
        initial_cash: Money::new(Decimal::from(100_000), Currency::INR),
        cost_model: CostModel::in_delivery(),
        risk_limits: RiskLimits {
            max_order_notional: Decimal::from(1_000_000),
            max_position_weight_pct: Decimal::from(100),
            max_daily_loss: Decimal::from(1_000_000),
            kill_switch_armed: false,
        },
        allow_short: false,
        fill_timing: FillTiming::NextOpen,
    };
    run_replay(spec.clone().build().unwrap().as_mut(), events, &cfg).unwrap()
}

fn built_in(name: &str) -> TomlStrategySpec {
    let spec = resolve_strategy_spec(name, Qty::new(Decimal::ONE)).unwrap();
    spec.with_size("20%").unwrap()
}

/// `scripts/check_backtest.py` worked the expected numbers out without this engine.
#[test]
fn matches_the_hand_calculation() {
    let expected: Value = serde_json::from_str(include_str!("data/hand_expected.json")).unwrap();
    let decimal = |v: &Value| v.as_str().unwrap().parse::<Decimal>().unwrap();
    let result = replay(&built_in("sma-cross"), &prices("NSE:HAND", 0));

    let want: Vec<_> = expected["fills"].as_array().unwrap().iter().collect();
    assert!(want.len() >= 10, "too few trades to prove anything");
    assert_eq!(result.fills.len(), want.len());
    for (fill, want) in result.fills.iter().zip(want) {
        assert_eq!(fill.ts_ns.div_euclid(DAY_NS), want["day"].as_i64().unwrap());
        assert_eq!(fill.side == Side::Buy, want["side"] == "buy");
        assert_eq!(fill.fill_qty.as_decimal(), decimal(&want["qty"]));
        assert_eq!(fill.fill_price.as_decimal(), decimal(&want["price"]));
        assert_eq!(fill.fee.amount, decimal(&want["fee"]));
    }
    assert_eq!(result.total_fees, decimal(&expected["total_fees"]));
    assert_eq!(result.final_equity, decimal(&expected["final_equity"]));
    let close = |got: f64, want: &Value| (got - want.as_f64().unwrap()).abs() < 1e-9;
    assert!(close(
        result.max_drawdown_pct,
        &expected["max_drawdown_pct"]
    ));
    assert!(close(result.sharpe.unwrap(), &expected["sharpe"]));
}

#[test]
fn later_prices_never_change_earlier_trades() {
    const CUT: usize = 200;
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/strategies");
    let mut specs: Vec<TomlStrategySpec> = ["sma-cross", "rsi-reversion", "breakout"]
        .map(built_in)
        .into();
    for entry in std::fs::read_dir(examples).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "toml") {
            let spec = resolve_strategy_spec(path.to_str().unwrap(), Qty::new(Decimal::ONE));
            specs.push(spec.unwrap());
        }
    }
    assert!(specs.len() > 3, "no example strategies found");

    // Different stretches of the same prices, so that the shares do not move together.
    let symbols = ["A", "B", "C", "D", "E", "F"].map(|s| format!("NSE:{s}"));
    let ids: Vec<InstrumentId> = symbols.iter().map(|s| s.parse().unwrap()).collect();
    let mut events: Vec<MarketEvent> = symbols
        .iter()
        .enumerate()
        .flat_map(|(i, symbol)| prices(symbol, i * 7).into_iter().take(260))
        .collect();
    events.sort_by_key(|e| (e.ts_ns(), e.instrument().to_string()));
    let past = &events[..CUT * symbols.len()];
    let end_ns = past.last().unwrap().ts_ns();

    let mut traded = 0;
    for spec in specs {
        let spec = spec.with_symbols(&ids);
        let short = replay(&spec, past).fills;
        let mut long = replay(&spec, &events).fills;
        long.retain(|f| f.ts_ns <= end_ns);
        traded += usize::from(!short.is_empty());
        assert_eq!(short, long, "{} used later prices", spec.name);
    }
    assert!(
        traded >= 5,
        "only {traded} strategies traded before the cut"
    );
}
