//! Dividends in backtests, with every number worked out by hand.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use stockwise_bus::EventEnvelope;
use stockwise_engine::benchmark::assess;
use stockwise_engine::{
    CostModel, DividendSet, FillTiming, ReplayConfig, ReplayResult, Strategy, StrategyContext,
    closed_results, resolve_strategy_spec, run_cpcv, run_replay, run_walk_forward,
};
use stockwise_types::{
    Bar, Currency, Dividend, InstrumentId, MarketEvent, Money, OrderIntent, OrderType, Price, Qty,
    RiskLimits, Side, TimeInForce,
};

const DAY: i64 = 86_400_000_000_000;
const MINUTE: i64 = 60_000_000_000;
/// 14:30 UTC, when New York opens in winter.
const OPEN: i64 = 870 * MINUTE;

fn id(symbol: &str) -> InstrumentId {
    symbol.parse().unwrap()
}

fn bar(symbol: &str, open_ts_ns: i64, length: i64, price: Decimal) -> MarketEvent {
    let px = Price::try_new(price).unwrap();
    MarketEvent::Bar(Bar {
        instrument: id(symbol),
        open_ts_ns,
        close_ts_ns: open_ts_ns + length - 1,
        open: px,
        high: px,
        low: px,
        close: px,
        volume: dec!(1000),
    })
}

/// One bar a day from day 0.
fn daily(symbol: &str, prices: &[Decimal]) -> Vec<MarketEvent> {
    (0_i64..)
        .zip(prices)
        .map(|(day, &p)| bar(symbol, day * DAY + OPEN, 390 * MINUTE, p))
        .collect()
}

fn dividend(symbol: &str, ex_ns: i64, amount: Decimal) -> Dividend {
    Dividend {
        instrument: id(symbol),
        ex_ns,
        amount,
    }
}

fn on_day(symbol: &str, day: i64, amount: Decimal) -> Dividend {
    dividend(symbol, day * DAY + OPEN, amount)
}

fn cfg(dividends: Vec<Dividend>) -> ReplayConfig {
    ReplayConfig {
        initial_cash: Money::new(dec!(10000), Currency::USD),
        cost_model: CostModel::none(),
        risk_limits: RiskLimits {
            max_order_notional: dec!(1000000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(1000000),
            kill_switch_armed: false,
        },
        allow_short: true,
        fill_timing: FillTiming::NextOpen,
        fill_model: stockwise_engine::FillModel::Fixed,
        dividends: DividendSet {
            counted: true,
            dividends,
            missing: Vec::new(),
        },
    }
}

/// Market orders placed on the event with the given number, so filled at the next bar's open.
struct Script(Vec<(usize, &'static str, Side, i64)>, usize);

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
        let due = self.0.iter().enumerate().filter(|(_, o)| o.0 == now);
        due.map(|(i, &(_, symbol, side, qty))| OrderIntent::Submit {
            client_order_id: format!("o{i}"),
            instrument: id(symbol),
            side,
            qty: Qty::new(qty.into()),
            order_type: OrderType::Market,
            tif: TimeInForce::Gtc,
        })
        .collect()
    }
}

fn run(
    events: &[MarketEvent],
    orders: &[(usize, &'static str, Side, i64)],
    cfg: &ReplayConfig,
) -> ReplayResult {
    run_replay(&mut Script(orders.to_vec(), 0), events, cfg).unwrap()
}

fn curve(result: &ReplayResult) -> Vec<Decimal> {
    result.equity_curve.iter().map(|p| p.1).collect()
}

/// Ex-date on day 2, when the price opens 2 lower.
fn drop_by_the_dividend() -> Vec<MarketEvent> {
    daily("KO", &[dec!(100), dec!(100), dec!(98), dec!(98), dec!(98)])
}

#[test]
fn a_holding_over_the_ex_date_is_paid_with_the_price_drop() {
    let events = drop_by_the_dividend();
    let cfg = cfg(vec![on_day("KO", 2, dec!(2))]);
    let r = run(&events, &[(0, "KO", Side::Buy, 10)], &cfg);
    // Bought at 100 on day 1. Day 2: 20 less in shares, 20 more in cash.
    assert_eq!(curve(&r), [dec!(10000); 5]);
    assert_eq!(r.total_dividends, dec!(20));
    let [paid] = &r.dividend_payments[..] else {
        panic!("{:?}", r.dividend_payments)
    };
    assert_eq!((paid.qty, paid.cash), (dec!(10), dec!(20)));
    assert_eq!((paid.ts_ns, paid.fills_before), (2 * DAY + OPEN, 1));
    assert_eq!(r.trades, 0, "still held, so no trade has the dividend yet");

    let mut off = cfg.clone();
    off.dividends.counted = false;
    let r = run(&events, &[(0, "KO", Side::Buy, 10)], &off);
    assert_eq!(r.final_equity, dec!(9980));
    assert!(r.dividend_payments.is_empty());
}

#[test]
fn a_buy_on_the_ex_date_gets_nothing_and_a_sale_on_it_keeps_the_dividend() {
    let events = drop_by_the_dividend();
    let cfg = cfg(vec![on_day("KO", 2, dec!(3))]);
    let buyer = run(&events, &[(1, "KO", Side::Buy, 10)], &cfg);
    assert_eq!(buyer.fills[0].fill_price.as_decimal(), dec!(98));
    assert_eq!(buyer.total_dividends, dec!(0));
    assert_eq!(buyer.final_equity, dec!(10000));

    let orders = [(0, "KO", Side::Buy, 10), (1, "KO", Side::Sell, 10)];
    let seller = run(&events, &orders, &cfg);
    assert_eq!(seller.fills[1].ts_ns, 2 * DAY + OPEN);
    // Lost 20 on the price and got 30: a winning trade only with the dividend.
    assert_eq!(seller.final_equity, dec!(10010));
    assert_eq!((seller.trades, seller.winning_trades), (1, 1));
}

#[test]
fn a_sale_takes_the_dividends_of_the_oldest_shares() {
    let prices = [100, 100, 98, 98, 98, 97, 97].map(Decimal::from);
    let events = daily("KO", &prices);
    let cfg = cfg(vec![on_day("KO", 2, dec!(2)), on_day("KO", 5, dec!(1))]);
    let orders = [
        (0, "KO", Side::Buy, 10),
        (2, "KO", Side::Buy, 10),
        (3, "KO", Side::Sell, 15),
        (5, "KO", Side::Sell, 8),
    ];
    let r = run(&events, &orders, &cfg);
    let results = closed_results(&r.fills, &r.dividend_payments, Currency::USD).unwrap();
    // 10 at 100 with 20 of dividends and 5 at 98 with none, sold at 98.
    // Then 5 at 98 with 5, sold at 97, and 3 sold short.
    assert_eq!(results, [None, None, Some(dec!(0)), Some(dec!(0))]);
    assert_eq!(r.total_dividends, dec!(25));
    assert_eq!(r.final_equity, dec!(10000));
}

#[test]
fn two_symbols_are_paid_on_their_own_dates() {
    let a = daily("KO", &[dec!(100), dec!(100), dec!(98), dec!(98)]);
    let b = daily("PEP", &[dec!(50), dec!(50), dec!(50), dec!(49)]);
    let events: Vec<MarketEvent> = a.into_iter().zip(b).flat_map(|(a, b)| [a, b]).collect();
    let cfg = cfg(vec![
        on_day("PEP", 3, dec!(1.5)),
        on_day("KO", 2, dec!(2)),
        on_day("PEP", 0, dec!(9)),
    ]);
    let orders = [(0, "KO", Side::Buy, 10), (1, "PEP", Side::Buy, 20)];
    let r = run(&events, &orders, &cfg);
    let paid: Vec<_> = r
        .dividend_payments
        .iter()
        .map(|p| (p.instrument.symbol().to_string(), p.cash))
        .collect();
    assert_eq!(paid, [("KO".into(), dec!(20)), ("PEP".into(), dec!(30))]);
    assert_eq!(r.final_equity, dec!(10010));
}

#[test]
fn a_later_split_leaves_the_cash_the_same() {
    // 0.80 a share before a 4:1 split is 0.20 on prices adjusted for it.
    let raw = daily("AAPL", &[dec!(400), dec!(400), dec!(400)]);
    let adjusted = daily("AAPL", &[dec!(100), dec!(100), dec!(100)]);
    let before = run(
        &raw,
        &[(0, "AAPL", Side::Buy, 10)],
        &cfg(vec![on_day("AAPL", 2, dec!(0.80))]),
    );
    let after = run(
        &adjusted,
        &[(0, "AAPL", Side::Buy, 40)],
        &cfg(vec![on_day("AAPL", 2, dec!(0.20))]),
    );
    assert_eq!(before.total_dividends, dec!(8));
    assert_eq!(after.final_equity, before.final_equity);
}

#[test]
fn a_short_position_pays() {
    let cfg = cfg(vec![on_day("KO", 2, dec!(2))]);
    let orders = [(0, "KO", Side::Sell, 10), (3, "KO", Side::Buy, 10)];
    let r = run(&drop_by_the_dividend(), &orders, &cfg);
    // The 20 won on the price are paid out again.
    assert_eq!(r.total_dividends, dec!(-20));
    assert_eq!(r.final_equity, dec!(10000));
    assert_eq!((r.trades, r.winning_trades), (1, 0));
}

#[test]
fn a_daily_bar_counts_by_its_day_and_a_late_bar_still_pays() {
    let cfg = cfg(vec![on_day("KO", 2, dec!(2))]);
    // Bars stamped at midnight, before the open that the dividend is stamped with.
    let midnight: Vec<MarketEvent> = (0..4).map(|d| bar("KO", d * DAY, DAY, dec!(100))).collect();
    // Bought on day 1, sold at the ex-date's open.
    let orders = [(0, "KO", Side::Buy, 10), (1, "KO", Side::Sell, 10)];
    assert_eq!(run(&midnight, &orders, &cfg).total_dividends, dec!(20));

    // No trading on the ex-date.
    let mut events = drop_by_the_dividend();
    events.remove(2);
    let r = run(&events, &[(0, "KO", Side::Buy, 10)], &cfg);
    assert_eq!(r.dividend_payments[0].ts_ns, 3 * DAY + OPEN);
}

#[test]
fn minute_bars_pay_once_and_not_in_the_session_before() {
    // Sydney opens at 23:00 UTC, so the session before the ex-date ends on the same UTC day.
    let sydney = 23 * 60 * MINUTE;
    let ex = 2 * DAY + sydney;
    let mut events = Vec::new();
    for day in 0..4 {
        for minute in [0, 1, 2, 300] {
            let at = day * DAY + sydney + minute * MINUTE;
            events.push(bar("BHP.AX", at, MINUTE, dec!(40)));
        }
    }
    let cfg = cfg(vec![dividend("BHP.AX", ex, dec!(1))]);
    // Event 7 is the last minute of the session before, 8 the first of the ex-date.
    let last_before = run(&events, &[(6, "BHP.AX", Side::Buy, 10)], &cfg);
    assert_eq!(last_before.dividend_payments.len(), 1);
    assert_eq!(last_before.dividend_payments[0].ts_ns, ex);
    assert_eq!(last_before.total_dividends, dec!(10));
    let first_after = run(&events, &[(7, "BHP.AX", Side::Buy, 10)], &cfg);
    assert_eq!(first_after.total_dividends, dec!(0));
}

#[test]
fn folds_pay_only_what_they_held_themselves() {
    let events = daily("KO", &[dec!(100); 12]);
    // Ex-dates: inside the first training part, on its last bar, on the first bar of its test.
    let cfg = cfg([2, 5, 6].map(|d| on_day("KO", d, dec!(1))).to_vec());
    let report = run_walk_forward(&events, 0, 6, 3, 3, &cfg, |_| {
        Ok(Box::new(Script(vec![(0, "KO", Side::Buy, 10)], 0)))
    })
    .unwrap();
    let paid: Vec<_> = report
        .folds
        .iter()
        .map(|f| (f.in_sample.total_dividends, f.out_of_sample.total_dividends))
        .collect();
    // Each part buys on its second bar. Fold 2 trains on days 3 to 8 and holds from day 4.
    assert_eq!(paid, [(dec!(20), dec!(0)), (dec!(20), dec!(0))]);
}

#[test]
fn cross_validation_uses_the_same_returns_as_the_backtest() {
    let price = |i: i64| Decimal::from(100 + (i % 40 - 20).abs() + i / 10);
    let prices: Vec<Decimal> = (0..400).map(price).collect();
    let events = daily("KO", &prices);
    let every_30_days = (1..13).map(|i| on_day("KO", i * 30, dec!(5))).collect();
    let cfg = cfg(every_30_days);
    let spec = resolve_strategy_spec("breakout", Qty::new(dec!(10))).unwrap();
    let whole = run_replay(spec.clone().build().unwrap().as_mut(), &events, &cfg).unwrap();
    assert!(whole.total_dividends > dec!(0));
    // Every dividend is in exactly one period's return.
    let grown = whole
        .period_returns()
        .iter()
        .fold(1.0, |v, r| v * (1.0 + r));
    assert!(((grown - 1.0) * 100.0 - whole.total_return_pct).abs() < 1e-9);
    let report = run_cpcv(&spec, &[], &events, &cfg).unwrap();
    assert_eq!(report.trials[0].total_return_pct, whole.total_return_pct);
}

#[test]
fn buy_and_hold_gets_the_same_dividends_and_the_result_says_so() {
    let events = drop_by_the_dividend();
    let mut cfg = cfg(vec![on_day("KO", 2, dec!(2))]);
    let orders = [(0, "KO", Side::Buy, 50)];
    let r = run(&events, &orders, &cfg);
    let a = assess(&r, &events, &cfg, Err("none".into()), 0, 0, Vec::new()).unwrap();
    // 100 shares from day 0 lose 200 and get 200, kept as cash.
    assert_eq!(a.buy_and_hold.dividends_received, dec!(200));
    assert_eq!(a.buy_and_hold.final_equity, dec!(10000));
    assert!(a.buy_and_hold.includes_dividends);
    let d = a.dividends.unwrap();
    assert_eq!((d.received, d.return_pct), (dec!(100), 1.0));
    assert!(
        d.note
            .starts_with("100.00 received before tax, 1.00 points"),
        "{}",
        d.note
    );
    // 5000 of 10000 on day 1, then 4900: the dividend is cash, not a position.
    let used = (0.5 + 0.49 * 3.0) / 5.0 * 100.0;
    assert!((a.exposure.avg_cash_used_pct - used).abs() < 1e-9);

    cfg.dividends = DividendSet::new(true);
    cfg.dividends.add(&id("KO"), Vec::new(), false);
    let r = run(&events, &orders, &cfg);
    let a = assess(&r, &events, &cfg, Err("none".into()), 0, 0, Vec::new()).unwrap();
    assert!(!a.buy_and_hold.includes_dividends);
    let note = a.dividends.unwrap().note;
    assert!(note.contains("Dividends of KO are not available"), "{note}");

    cfg.dividends = DividendSet::new(false);
    let a = assess(&r, &events, &cfg, Err("none".into()), 0, 0, Vec::new()).unwrap();
    assert!(a.dividends.unwrap().note.starts_with("Not counted"));
}

/// Today's result after every bar, and what the old rule, the loss since purchase, says.
struct Daily(Vec<(Decimal, Decimal)>, usize);

impl Strategy for Daily {
    fn name(&self) -> &str {
        "daily"
    }

    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let price_of = |i: &InstrumentId| ctx.last_price(i);
        let (today, unsure) = ctx.ledger.today_pnl(Currency::USD, price_of).unwrap();
        assert!(unsure.is_empty());
        let open = ctx
            .ledger
            .position(env.payload.instrument())
            .map_or(dec!(0), |p| {
                let price = ctx.last_price(&p.instrument).unwrap();
                p.checked_unrealized_pnl(price).unwrap()
            });
        let before = ctx.ledger.daily_pnl(Currency::USD) + open;
        self.0.push((today, before));
        self.1 += 1;
        if self.1 > 1 {
            return Vec::new();
        }
        vec![OrderIntent::Submit {
            client_order_id: "in".into(),
            instrument: env.payload.instrument().clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Market,
            tif: TimeInForce::Gtc,
        }]
    }
}

#[test]
fn a_dividend_offsets_the_drop_on_its_ex_date_and_leaves_the_next_day_clean() {
    // Bought on day 1. On day 3 the price drops by the dividend of 10 and by 2 more.
    let prices = [100, 100, 100, 88, 88].map(Decimal::from);
    let mut strategy = Daily(Vec::new(), 0);
    let cfg = cfg(vec![on_day("AAPL", 3, dec!(10))]);
    run_replay(&mut strategy, &daily("AAPL", &prices), &cfg).unwrap();
    let (today, before): (Vec<_>, Vec<_>) = strategy.0.into_iter().unzip();
    assert_eq!(today, [0, 0, 0, -20, 0].map(Decimal::from));
    // The loss since purchase forgot the dividend the day after.
    assert_eq!(before, [0, 0, 0, -20, -120].map(Decimal::from));
}
