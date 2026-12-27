//! Bars between a minute and a day, and weekly ones, in a backtest: figures by the year, dividends,
//! baskets and the volume limit. How the bars are built is tested where that happens.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use stockwise_bus::{EventEnvelope, SimulatedClock};
use stockwise_engine::benchmark::assess;
use stockwise_engine::{
    CostModel, DividendSet, FillModel, FillTiming, OrderTerms, PortfolioLedger, ReplayConfig,
    ReplayResult, SimBroker, Strategy, StrategyContext, TomlStrategySpec, resolve_strategy_spec,
    run_cpcv, run_replay, run_walk_forward, step,
};
use stockwise_types::{
    Bar, Currency, Dividend, InstrumentId, MarketEvent, Money, OrderIntent, OrderType, Price, Qty,
    RiskLimits, Side, TimeInForce,
};

const MINUTE: i64 = 60 * 1_000_000_000;
const DAY: i64 = 1_440 * MINUTE;
/// Monday, 5 January 2026.
const MONDAY: i64 = 20_458;
/// 14:30 UTC, when New York opens in winter.
const OPEN: i64 = 870 * MINUTE;
/// What a year of daily bars counts.
const DAYS: f64 = 252.0;

fn id(symbol: &str) -> InstrumentId {
    symbol.parse().unwrap()
}

fn bar(symbol: &str, open_ts_ns: i64, end: i64, open: Decimal, close: Decimal) -> MarketEvent {
    let px = |p| Price::try_new(p).unwrap();
    MarketEvent::Bar(Bar {
        instrument: id(symbol),
        open_ts_ns,
        close_ts_ns: end - 1,
        open: px(open),
        high: px(open.max(close)),
        low: px(open.min(close)),
        close: px(close),
        volume: dec!(1000),
    })
}

/// A week from Monday's open to Friday's close.
fn week(symbol: &str, n: i64, open: Decimal, close: Decimal) -> MarketEvent {
    let from = (MONDAY + 7 * n) * DAY + OPEN;
    bar(symbol, from, from + 4 * DAY + 390 * MINUTE, open, close)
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
        allow_short: false,
        fill_timing: FillTiming::NextOpen,
        fill_model: FillModel::Fixed,
        dividends: DividendSet {
            counted: true,
            dividends,
            missing: Vec::new(),
        },
    }
}

/// Market orders placed on the bar with the given number, so filled at the next open.
struct Script(Vec<(usize, Side, i64)>, usize);

impl Strategy for Script {
    fn name(&self) -> &str {
        "script"
    }

    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        _ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let now = self.1;
        self.1 += 1;
        let due = self.0.iter().enumerate().filter(|(_, (at, ..))| *at == now);
        due.map(|(n, (_, side, qty))| OrderIntent::Submit {
            client_order_id: format!("script-{n}"),
            instrument: env.payload.instrument().clone(),
            side: *side,
            qty: Qty::new(Decimal::from(*qty)),
            order_type: OrderType::Market,
            tif: TimeInForce::Gtc,
        })
        .collect()
    }
}

fn script(
    events: &[MarketEvent],
    cfg: &ReplayConfig,
    orders: &[(usize, Side, i64)],
) -> ReplayResult {
    run_replay(&mut Script(orders.to_vec(), 0), events, cfg).unwrap()
}

/// Prices that go up and down without a trend.
fn waves(n: i64) -> Decimal {
    Decimal::from(100 + (n % 23 - 11).abs() + n * 7 % 5)
}

/// `count` bars of `minutes` each, in sessions of `session` minutes.
fn bars(symbol: &str, minutes: i64, session: i64, count: i64) -> Vec<MarketEvent> {
    let per_day = (session + minutes - 1) / minutes;
    (0..count)
        .map(|n| {
            let day = n / per_day;
            // Weekends are left out.
            let open = (MONDAY + day / 5 * 7 + day % 5) * DAY + OPEN;
            let from = open + n % per_day * minutes * MINUTE;
            let end = (from + minutes * MINUTE).min(open + session * MINUTE);
            bar(symbol, from, end, waves(n), waves(n + 1))
        })
        .collect()
}

#[test]
fn a_dividend_inside_a_week_goes_to_whoever_held_since_its_open() {
    let flat = |n| week("KO", n, dec!(100), dec!(100));
    let events: Vec<_> = (0..5).map(flat).collect();
    // Wednesday of the third week.
    let ex_ns = (MONDAY + 16) * DAY + OPEN;
    let paid = Dividend {
        instrument: id("KO"),
        ex_ns,
        amount: dec!(2),
    };
    let cfg = cfg(vec![paid]);
    let received = |orders: &[(usize, Side, i64)]| script(&events, &cfg, orders).total_dividends;
    // Bought at the open of that week, before the ex-date.
    let bought = script(&events, &cfg, &[(1, Side::Buy, 10)]);
    assert_eq!(bought.total_dividends, dec!(20));
    assert_eq!(bought.dividend_payments[0].ts_ns, ex_ns);
    // The close of that week has the drop of the price in it, so the cash is there with it.
    assert_eq!(bought.equity_curve[1].1, dec!(10000));
    assert_eq!(bought.equity_curve[2].1, dec!(10020));
    // Sold at that open, and bought a week later.
    assert_eq!(
        received(&[(0, Side::Buy, 10), (1, Side::Sell, 10)]),
        dec!(0)
    );
    assert_eq!(received(&[(2, Side::Buy, 10)]), dec!(0));
    // Sold a week later: held over the ex-date.
    assert_eq!(
        received(&[(0, Side::Buy, 10), (2, Side::Sell, 10)]),
        dec!(20)
    );
    // It is paid once, also when it falls in the last week, and buy and hold gets the same.
    let last = script(&events[..3], &cfg, &[(0, Side::Buy, 10)]);
    assert_eq!(last.total_dividends, dec!(20));
    let index = Err("none".into());
    let seen = assess(&bought, &events, &cfg, index, 0, 0, Vec::new()).unwrap();
    assert_eq!(seen.buy_and_hold.dividends_received, dec!(200));
}

#[test]
fn a_dividend_on_monday_goes_to_whoever_held_over_the_weekend() {
    let flat = |n| week("KO", n, dec!(100), dec!(100));
    let events: Vec<_> = (0..4).map(flat).collect();
    for stamp in [OPEN, 0] {
        let cfg = cfg(vec![Dividend {
            instrument: id("KO"),
            ex_ns: (MONDAY + 14) * DAY + stamp,
            amount: dec!(2),
        }]);
        let received = |orders: &[_]| script(&events, &cfg, orders).total_dividends;
        assert_eq!(received(&[(1, Side::Buy, 10)]), dec!(0), "{stamp}");
        assert_eq!(received(&[(0, Side::Buy, 10)]), dec!(20), "{stamp}");
        let sold = [(0, Side::Buy, 10), (1, Side::Sell, 10)];
        assert_eq!(received(&sold), dec!(20), "{stamp}");
    }
}

/// The Sharpe and Sortino ratio of one strategy, and the returns behind them.
fn ratios(events: &[MarketEvent]) -> (f64, f64, Vec<f64>) {
    let orders: Vec<_> = (0..events.len())
        .step_by(9)
        .enumerate()
        .map(|(n, at)| (at, if n % 2 == 0 { Side::Buy } else { Side::Sell }, 20))
        .collect();
    let result = script(events, &cfg(Vec::new()), &orders);
    let returns = result.period_returns();
    (result.sharpe.unwrap(), result.sortino.unwrap(), returns)
}

#[test]
fn yearly_figures_count_the_bars_of_a_year() {
    let each = |returns: &[f64]| {
        let n = returns.len() as f64;
        let mean = returns.iter().sum::<f64>() / n;
        let var = returns.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / (n - 1.0);
        let down = returns.iter().map(|r| r.min(0.0).powi(2)).sum::<f64>() / n;
        (mean / var.sqrt(), mean / down.sqrt())
    };
    let weeks: Vec<_> = (0..120)
        .map(|n| week("KO", n, waves(n), waves(n + 1)))
        .collect();
    for (what, events, year) in [
        ("minutes", bars("KO", 1, 390, 800), DAYS),
        ("days", bars("KO", 390, 390, 120), DAYS),
        ("weeks", weeks, 52.0),
        ("5 minutes", bars("KO", 5, 390, 400), 78.0 * DAYS),
        ("15 minutes", bars("KO", 15, 390, 400), 26.0 * DAYS),
        ("30 minutes", bars("KO", 30, 390, 400), 13.0 * DAYS),
        ("hours", bars("KO", 60, 390, 120), 7.0 * DAYS),
        ("hours in Mumbai", bars("INFY.NS", 60, 375, 120), 7.0 * DAYS),
        (
            "hours of a coin",
            bars("BTC-USD", 60, 1_440, 200),
            24.0 * 365.0,
        ),
    ] {
        let (sharpe, sortino, returns) = ratios(&events);
        let (one, other) = each(&returns);
        assert!(
            (sharpe - one * f64::sqrt(year)).abs() < 1e-9,
            "{what}: {sharpe}"
        );
        assert!(
            (sortino - other * f64::sqrt(year)).abs() < 1e-9,
            "{what}: {sortino}"
        );
    }
}

#[test]
fn the_luck_checks_use_the_same_year() {
    let spec = resolve_strategy_spec("sma-cross", Qty::new(dec!(10))).unwrap();
    let hours = bars("KO", 60, 390, 900);
    // The same prices with a day for each hour.
    let days = bars("KO", 390, 390, 900);
    let cfg = cfg(Vec::new());
    let factor = 7_f64.sqrt();
    let near = |a: f64, b: f64| assert!((a - b * factor).abs() < 1e-9, "{a} and {b}");

    let by_hour = run_cpcv(&spec, &[], &hours, &cfg).unwrap();
    let by_day = run_cpcv(&spec, &[], &days, &cfg).unwrap();
    for (a, b) in by_hour.trials.iter().zip(&by_day.trials) {
        near(a.sharpe, b.sharpe);
    }
    near(by_hour.pbo.median_oos_sharpe, by_day.pbo.median_oos_sharpe);
    // What is no yearly figure does not change with the size of the bars.
    assert_eq!(by_hour.pbo.pbo, by_day.pbo.pbo);
    assert_eq!(by_hour.best_dsr, by_day.best_dsr);
    assert_eq!(
        (by_hour.purge, by_hour.periods),
        (by_day.purge, by_day.periods)
    );

    let folds = |events: &[MarketEvent]| {
        let build = |_: &[MarketEvent]| spec.clone().build();
        let report = run_walk_forward(events, 0, 300, 200, 200, &cfg, build).unwrap();
        let sharpe = report.folds.iter().map(|f| f.out_of_sample.sharpe);
        sharpe.flatten().collect::<Vec<f64>>()
    };
    let (by_hour, by_day) = (folds(&hours), folds(&days));
    assert!(by_hour.len() > 1 && by_hour.len() == by_day.len());
    by_hour.iter().zip(&by_day).for_each(|(a, b)| near(*a, *b));
}

#[test]
fn a_monthly_basket_of_weeks_begins_with_the_week_that_ends_in_the_month() {
    let ids = [id("AAPL"), id("MSFT")];
    let text = "name = 'b'\nkind = 'rebalance'\nevery = 'month'\n";
    let spec: TomlStrategySpec = toml::from_str(text).unwrap();
    let spec = spec.with_symbols(&ids);
    let mut events = Vec::new();
    for n in 0..9 {
        // Apart from each other, so that every rebalance trades.
        events.push(week(
            "AAPL",
            n,
            Decimal::from(100 + 10 * n),
            Decimal::from(100 + 10 * n),
        ));
        events.push(week("MSFT", n, dec!(100), dec!(100)));
    }
    // A holiday on the second Monday: these bars begin on Tuesday.
    for event in &mut events[2..4] {
        if let MarketEvent::Bar(bar) = event {
            bar.open_ts_ns += DAY;
        }
    }
    let result = run_replay(spec.build().unwrap().as_mut(), &events, &cfg(Vec::new())).unwrap();
    let mut days: Vec<i64> = result
        .fills
        .iter()
        .map(|f| f.ts_ns / DAY - MONDAY)
        .collect();
    days.dedup();
    // Decided on 9 January and filled on the Tuesday after it. The week that ends on 6 February is the
    // first of that month: its sell fills on the 9th, and the buy that it pays for on the 16th.
    assert_eq!(days, [8, 35, 42]);
}

#[test]
fn an_order_gets_its_share_of_the_volume_of_its_own_bar() {
    let cfg = ReplayConfig {
        initial_cash: Money::new(dec!(100000), Currency::USD),
        fill_model: FillModel::default(),
        ..cfg(Vec::new())
    };
    let weeks: Vec<_> = (0..4).map(|n| week("KO", n, dec!(10), dec!(10))).collect();
    let hours = bars("KO", 60, 390, 4);
    for events in [weeks, hours] {
        let result = script(&events, &cfg, &[(0, Side::Buy, 150)]);
        let got = result.fills.iter().map(|f| f.fill_qty.as_decimal());
        // 10% of 1000, and the rest at the next open.
        assert_eq!(got.collect::<Vec<_>>(), [dec!(100), dec!(50)]);
        assert_eq!(result.volume.cut.len(), 1);
    }
}

#[test]
fn a_loss_of_a_whole_week_counts_for_the_daily_limit() {
    let mut cfg = cfg(Vec::new());
    cfg.risk_limits.max_daily_loss = dec!(50);
    let run = |prices: [i64; 4]| {
        let weeks = (0..4)
            .zip(prices)
            .map(|(n, p)| week("KO", n, p.into(), p.into()));
        let orders = [(0, Side::Buy, 10), (2, Side::Buy, 10)];
        let result = script(&weeks.collect::<Vec<_>>(), &cfg, &orders);
        (result.fills.len(), result.reject_reasons)
    };
    assert_eq!(run([100, 100, 96, 96]).0, 2);
    // 60 in the week whose close the second order is decided on.
    let (fills, refused) = run([100, 100, 94, 94]);
    assert_eq!(fills, 1);
    assert!(refused.keys().next().unwrap().contains("max daily loss"));
}

/// `step` gives a broker one bar after the other, without the opens that a backtest shows it first.
#[test]
fn a_dividend_inside_a_week_is_the_same_bar_by_bar() {
    let events: Vec<_> = (0..5)
        .map(|n| week("KO", n, dec!(100), dec!(100)))
        .collect();
    let cfg = cfg(vec![Dividend {
        instrument: id("KO"),
        ex_ns: (MONDAY + 16) * DAY + OPEN,
        amount: dec!(2),
    }]);
    for orders in [
        vec![(1, Side::Buy, 10)],
        vec![(0, Side::Buy, 10), (1, Side::Sell, 10)],
        vec![(2, Side::Buy, 10)],
        vec![(0, Side::Buy, 10), (2, Side::Sell, 10)],
    ] {
        let mut ledger = PortfolioLedger::new();
        ledger.deposit(cfg.initial_cash).unwrap();
        let terms = OrderTerms::Fixed {
            currency: Currency::USD,
            cost_model: Box::new(cfg.cost_model.clone()),
        };
        let broker = SimBroker::new(ledger, cfg.risk_limits, terms, cfg.fill_timing, false);
        let mut broker = broker
            .unwrap()
            .with_dividends(&cfg.dividends.dividends)
            .with_fill_model(cfg.fill_model, &[]);
        let (mut strategy, mut seq) = (Script(orders.clone(), 0), 0);
        let clock = SimulatedClock::new(events[0].ts_ns());
        for event in &events {
            clock.advance_to(event.ts_ns()).unwrap();
            step(&mut strategy, &mut broker, event, &clock, &mut seq).unwrap();
        }
        let paid: Decimal = broker.dividend_payments().iter().map(|p| p.cash).sum();
        let want = script(&events, &cfg, &orders).total_dividends;
        assert_eq!(paid, want, "{orders:?}");
    }
}

/// The share has no price of the first Monday, and the index has.
#[test]
fn the_index_covers_the_same_weeks_as_the_share() {
    let tuesday = {
        let from = (MONDAY + 1) * DAY + OPEN;
        bar(
            "KO",
            from,
            from + 3 * DAY + 390 * MINUTE,
            dec!(100),
            dec!(100),
        )
    };
    let rest = (1..4).map(|n| week("KO", n, dec!(100), dec!(100)));
    let events: Vec<_> = std::iter::once(tuesday).chain(rest).collect();
    let cfg = cfg(Vec::new());
    let result = script(&events, &cfg, &[]);
    let index = |weeks: &[i64]| {
        let bars = weeks
            .iter()
            .copied()
            .map(|n| week("^GSPC", n, dec!(100) + Decimal::from(n * 10), dec!(200)));
        let bars = bars.map(|event| match event {
            MarketEvent::Bar(bar) => bar,
            _ => unreachable!(),
        });
        assess(&result, &events, &cfg, Ok(bars.collect()), 0, 0, Vec::new()).unwrap()
    };
    let seen = index(&[-2, -1, 0, 1, 2, 3, 4, 5]).index.unwrap();
    assert_eq!(seen.equity_curve.len(), 4);
    // From the open of the first week on, at 100.
    assert!(
        (seen.total_return_pct - 100.0).abs() < 1e-6,
        "{}",
        seen.total_return_pct
    );
    // An index without one of the weeks is not compared, and that is said. In the middle a fall could be missed.
    for short in [[1, 2, 3], [0, 1, 2], [0, 2, 3]] {
        let seen = index(&short);
        assert_eq!(seen.index, None);
        assert!(seen.index_note.unwrap().contains("do not cover"));
    }
}
