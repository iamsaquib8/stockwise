//! Filling at the close must keep giving the numbers it gave before the fill model was shared.
//!
//! `close_fills.txt` was written by that engine. Since then only the day of the four orders that
//! waited (a2, b3, a5, b5) was changed by hand: such a fill is now dated at the bar's open.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use stockwise_bus::EventEnvelope;
use stockwise_engine::{
    CostModel, ReplayConfig, RsiReversionStrategy, SmaCrossStrategy, Strategy, StrategyContext,
    run_replay,
};
use stockwise_types::{
    Bar, Currency, InstrumentId, MarketEvent, Money, OrderIntent, OrderType, Price, Qty,
    RiskLimits, Side, TimeInForce,
};

const HOUR: i64 = 3_600 * 1_000_000_000;
const DAY: i64 = 24 * HOUR;

fn px(v: Decimal) -> Price {
    Price::try_new(v).unwrap()
}

fn inst(s: &str) -> InstrumentId {
    s.parse().unwrap()
}

/// Two symbols of daily bars on weekdays, with gaps between a close and the next open.
fn bars(days: i64) -> Vec<MarketEvent> {
    let mut seed = 7_u64;
    let mut step = |span: u64| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        Decimal::from((seed >> 33) % (2 * span + 1)) - Decimal::from(span)
    };
    let mut last = [dec!(1000), dec!(400)];
    let mut out = Vec::new();
    for day in (0..days).filter(|d| d % 7 < 5) {
        for (i, sym) in ["NSE:AAA", "NSE:BBB"].into_iter().enumerate() {
            let open = last[i] + step(5);
            let close = open + step(20);
            let high = open.max(close) + step(4).abs();
            let low = open.min(close) - step(4).abs();
            last[i] = close;
            let open_ts_ns = day * DAY + 4 * HOUR;
            out.push(MarketEvent::Bar(Bar {
                instrument: inst(sym),
                open_ts_ns,
                close_ts_ns: open_ts_ns + DAY - 1,
                open: px(open),
                high: px(high),
                low: px(low),
                close: px(close),
                volume: dec!(1000),
            }));
        }
    }
    out
}

struct Script(Vec<(usize, OrderIntent)>, usize);

impl Strategy for Script {
    fn name(&self) -> &str {
        "script"
    }

    fn on_event(
        &mut self,
        _env: &EventEnvelope<MarketEvent>,
        _ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let now = self.1;
        self.1 += 1;
        self.0
            .iter()
            .filter(|(at, _)| *at == now)
            .map(|(_, o)| o.clone())
            .collect()
    }
}

fn order(
    id: &str,
    sym: &str,
    side: Side,
    qty: i64,
    ot: OrderType,
    tif: TimeInForce,
) -> OrderIntent {
    OrderIntent::Submit {
        client_order_id: id.into(),
        instrument: inst(sym),
        side,
        qty: Qty::new(Decimal::from(qty)),
        order_type: ot,
        tif,
    }
}

fn script() -> Script {
    use Side::{Buy, Sell};
    use TimeInForce::{Gtc, Ioc};
    let limit = |p| OrderType::Limit { price: px(p) };
    let stop = |p| OrderType::Stop { trigger: px(p) };
    let (a, b) = ("NSE:AAA", "NSE:BBB");
    Script(
        vec![
            (0, order("a1", a, Buy, 10, OrderType::Market, Ioc)),
            (1, order("b1", b, Buy, 20, limit(dec!(450)), Ioc)),
            (1, order("b2", b, Buy, 20, limit(dec!(300)), Ioc)),
            (2, order("a2", a, Buy, 5, limit(dec!(992)), Gtc)),
            (3, order("a3", a, Sell, 4, OrderType::Market, Ioc)),
            (6, order("a4", a, Sell, 6, stop(dec!(988)), Gtc)),
            (7, order("b3", b, Sell, 10, limit(dec!(392)), Gtc)),
            (9, order("b4", b, Sell, 500, OrderType::Market, Ioc)),
            (12, order("a5", a, Buy, 8, stop(dec!(1010)), Gtc)),
            (13, order("b5", b, Buy, 7, limit(dec!(395)), Gtc)),
            (
                16,
                OrderIntent::Amend {
                    client_order_id: "a5".into(),
                    instrument: inst(a),
                    new_qty: Some(Qty::new(dec!(3))),
                    new_limit: None,
                },
            ),
            (
                21,
                OrderIntent::Cancel {
                    client_order_id: "b5".into(),
                    instrument: inst(b),
                },
            ),
            (24, order("a6", a, Sell, 2, OrderType::Market, Ioc)),
        ],
        0,
    )
}

fn cfg() -> ReplayConfig {
    ReplayConfig {
        initial_cash: Money::new(dec!(100000), Currency::INR),
        cost_model: CostModel::in_delivery(),
        risk_limits: RiskLimits {
            max_order_notional: dec!(50000),
            max_position_weight_pct: dec!(50),
            max_daily_loss: dec!(10000),
            kill_switch_armed: false,
        },
        allow_short: false,
        fill_timing: stockwise_engine::FillTiming::SameClose,
        fill_model: stockwise_engine::FillModel::Fixed,
        dividends: Default::default(),
    }
}

fn run(strategy: &mut dyn Strategy, days: i64) -> Vec<String> {
    let r = run_replay(strategy, &bars(days), &cfg()).unwrap();
    let mut out: Vec<String> = r
        .fills
        .iter()
        .map(|f| {
            format!(
                "{} {} {:?} {}@{} fee {} day {}",
                f.client_order_id,
                f.venue_order_id,
                f.side,
                f.fill_qty.as_decimal(),
                f.fill_price,
                f.fee.amount,
                f.ts_ns / DAY
            )
        })
        .collect();
    out.push(format!(
        "equity {} fees {} trades {} wins {} sharpe {:.9} dd {:.9}",
        r.final_equity,
        r.total_fees,
        r.trades,
        r.winning_trades,
        r.sharpe.unwrap_or_default(),
        r.max_drawdown_pct
    ));
    out
}

#[test]
fn close_fills_match_the_engine_before_the_shared_fill_model() {
    let qty = Qty::new(dec!(10));
    let mut got = run(&mut script(), 24);
    got.extend(run(&mut SmaCrossStrategy::new("sma", 2, 5, qty), 60));
    got.extend(run(
        &mut RsiReversionStrategy::new("rsi", 3, 30.0, 70.0, qty),
        60,
    ));
    let want: Vec<&str> = include_str!("close_fills.txt").lines().collect();
    assert_eq!(got, want, "\n{}", got.join("\n"));
}
