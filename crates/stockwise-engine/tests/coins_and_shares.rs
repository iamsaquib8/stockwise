//! Coins and shares in one backtest: whose charges an order pays, what a weekend does, and that `run` does the
//! same.

use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal_macros::dec;
use std::collections::BTreeMap;
use stockwise_bus::SimulatedClock;
use stockwise_engine::benchmark::assess;
use stockwise_engine::calendar::{BarSize, bars_per_year};
use stockwise_engine::{
    CostModel, FillModel, FillTiming, PaperBackplane, PaperBroker, PriceList, ReplayConfig,
    ReplayResult, TomlStrategySpec, period_count, run_cpcv, run_replay, run_walk_forward,
    split_warmup, step,
};
use stockwise_types::{
    Bar, Currency, Fill, InstrumentId, MarketEvent, Money, Price, RiskLimits, Side,
};

const HOUR_NS: i64 = 3_600 * 1_000_000_000;
const DAY_NS: i64 = 24 * HOUR_NS;
/// Friday 31 January 2025, counted from 1970-01-01.
const JAN_31: i64 = 20_119;
const SHARE: &str = "AAPL";
const COIN: &str = "COINBASE:BTC-USD";

fn id(symbol: &str) -> InstrumentId {
    symbol.parse().unwrap()
}

fn is_weekend(day: i64) -> bool {
    // 1970-01-01 was a Thursday.
    matches!((day + 3).rem_euclid(7), 5 | 6)
}

fn bar(
    symbol: &str,
    (open_ts_ns, close_ts_ns): (i64, i64),
    open: Decimal,
    close: Decimal,
) -> MarketEvent {
    let px = |v| Price::try_new(v).unwrap();
    MarketEvent::Bar(Bar {
        instrument: id(symbol),
        open_ts_ns,
        close_ts_ns,
        open: px(open),
        high: px(open.max(close)),
        low: px(open.min(close)),
        close: px(close),
        volume: dec!(100_000_000),
    })
}

/// A session in New York in winter.
fn share(day: i64, open: Decimal, close: Decimal) -> MarketEvent {
    let open_ns = day * DAY_NS + 14 * HOUR_NS + HOUR_NS / 2;
    bar(
        SHARE,
        (open_ns, day * DAY_NS + 21 * HOUR_NS - 1),
        open,
        close,
    )
}

/// A day in UTC.
fn coin(day: i64, open: Decimal, close: Decimal) -> MarketEvent {
    bar(COIN, (day * DAY_NS, (day + 1) * DAY_NS - 1), open, close)
}

fn sorted(mut events: Vec<MarketEvent>) -> Vec<MarketEvent> {
    events.sort_by_key(MarketEvent::ts_ns);
    events
}

/// Prices that move, without a pattern that matters. Shares have none on weekends.
fn prices(days: i64) -> Vec<MarketEvent> {
    let mut out = Vec::new();
    let wave = |base: i64, n: i64, size: i64| Decimal::from(base + (n * n * 7 + n * 13) % size);
    for n in 0..days {
        let day = JAN_31 + n;
        if !is_weekend(day) {
            out.push(share(day, wave(100, n, 11), wave(100, n + 1, 11)));
        }
        out.push(coin(
            day,
            wave(50_000, n, 9_001),
            wave(50_000, n + 1, 9_001),
        ));
    }
    sorted(out)
}

fn limits() -> RiskLimits {
    RiskLimits {
        max_order_notional: dec!(10_000_000),
        max_position_weight_pct: dec!(100),
        max_daily_loss: dec!(10_000_000),
        kill_switch_armed: false,
    }
}

fn costs() -> CostModel {
    let ids = [id(SHARE), id(COIN)];
    let market = PriceList::Usual.for_all(&ids, Currency::USD).unwrap();
    market.unwrap().0
}

fn cfg(cost_model: CostModel) -> ReplayConfig {
    ReplayConfig {
        initial_cash: Money::new(dec!(100_000), Currency::USD),
        cost_model,
        risk_limits: limits(),
        allow_short: false,
        fill_timing: FillTiming::NextOpen,
        fill_model: FillModel::Fixed,
        dividends: Default::default(),
    }
}

fn basket(rule: &str) -> TomlStrategySpec {
    let text = format!(
        "name = 'b'\nkind = 'rebalance'\n{rule}\n[weights]\n{SHARE} = '60%'\n\"{COIN}\" = '30%'"
    );
    let spec: TomlStrategySpec = toml::from_str(&text).unwrap();
    spec.with_symbols(&[id(SHARE), id(COIN)])
}

fn run(spec: &TomlStrategySpec, events: &[MarketEvent]) -> ReplayResult {
    let mut strategy = spec.clone().build().unwrap();
    let result = run_replay(strategy.as_mut(), events, &cfg(costs())).unwrap();
    assert!(
        result.reject_reasons.is_empty(),
        "{:?}",
        result.reject_reasons
    );
    result
}

fn day_of(ts_ns: i64) -> i64 {
    ts_ns.div_euclid(DAY_NS)
}

#[test]
fn each_order_pays_the_charges_of_its_own_instrument() {
    let result = run(&basket("every = 'week'"), &prices(60));
    let usual = |f: &Fill| CostModel::for_instrument(&f.instrument);
    let mut by_model: BTreeMap<String, Decimal> = BTreeMap::new();
    for f in &result.fills {
        let (price, qty) = (f.fill_price, f.fill_qty);
        let fee = usual(f).compute_fees(f.side, price, qty, Decimal::ONE, Currency::USD);
        assert_eq!(f.fee, fee, "{f:?}");
        *by_model.entry(usual(f).name).or_default() += fee.amount;
        let whole = f.fill_qty.as_decimal().fract().is_zero();
        assert_eq!(whole, f.instrument == id(SHARE), "{f:?}");
    }
    assert_eq!(by_model.len(), 2, "both traded");
    assert_eq!(result.fees_by_model, by_model);
    assert_eq!(by_model["us-zero"], dec!(0));
    assert!(by_model["crypto-bps"] > dec!(0));
    assert_eq!(by_model.values().sum::<Decimal>(), result.total_fees);

    // The open of the bar, and the slippage of the instrument.
    let first = |symbol: &str| {
        result
            .fills
            .iter()
            .find(|f| f.instrument == id(symbol))
            .unwrap()
    };
    for (symbol, factor) in [(SHARE, dec!(1.0005)), (COIN, dec!(1.001))] {
        let fill = first(symbol);
        let events = prices(60);
        let opened = events.iter().find_map(|e| match e {
            MarketEvent::Bar(b) if b.instrument == id(symbol) && b.open_ts_ns >= fill.ts_ns => {
                Some(b.open)
            }
            _ => None,
        });
        assert_eq!(
            fill.fill_price.as_decimal(),
            opened.unwrap().as_decimal() * factor,
            "{symbol}"
        );
    }
}

#[test]
fn a_basket_decides_only_on_days_on_which_the_shares_trade() {
    // The coin doubles on Saturday 1 February, the first day of a month, and the share opens higher on Monday.
    let (mon, tue) = (JAN_31 + 3, JAN_31 + 4);
    let flat = |day, price| {
        [
            share(day, price, price),
            coin(day, dec!(50_000), dec!(50_000)),
        ]
    };
    let mut events: Vec<MarketEvent> = (JAN_31 - 4..=JAN_31)
        .flat_map(|day| flat(day, dec!(100)))
        .collect();
    events.push(coin(JAN_31 + 1, dec!(50_000), dec!(100_000)));
    events.push(coin(JAN_31 + 2, dec!(100_000), dec!(100_000)));
    for day in mon..mon + 4 {
        events.push(share(day, dec!(110), dec!(110)));
        events.push(coin(day, dec!(100_000), dec!(100_000)));
    }
    let events = sorted(events);
    for rule in [
        "every = 'month'",
        "drift = '5%'",
        "every = 'month'\ndrift = '5%'",
    ] {
        let result = run(&basket(rule), &events);
        let after: Vec<(&str, Side, i64)> = (result.fills.iter())
            .filter(|f| day_of(f.ts_ns) > JAN_31)
            .map(|f| (f.instrument.symbol(), f.side, day_of(f.ts_ns)))
            .collect();
        // Decided at the end of Monday with Monday's price of the share. The sale of the coin fills when its next
        // day begins. The buy is sized at the end of Tuesday, and the share opens on Wednesday.
        let want = [("BTC-USD", Side::Sell, tue), (SHARE, Side::Buy, tue + 1)];
        assert_eq!(after, want, "{rule}");
        let bought = result.fills.last().unwrap();
        assert_eq!(bought.fill_price.as_decimal(), dec!(110) * dec!(1.0005));
    }
}

/// Saved prices can begin on any day. The coin alone must not use up the first rebalance of the year.
#[test]
fn prices_that_begin_on_a_weekend_do_not_leave_the_shares_out() {
    for skipped in 0..7 {
        let from_ns = (JAN_31 + skipped) * DAY_NS;
        let mut events = prices(40);
        events.retain(|e| matches!(e, MarketEvent::Bar(b) if b.open_ts_ns >= from_ns));
        let result = run(&basket("every = 'year'"), &events);
        let bought: Vec<&str> = result.fills.iter().map(|f| f.instrument.symbol()).collect();
        assert_eq!(bought, ["BTC-USD", SHARE], "{skipped}");
        for fill in &result.fills {
            let decided = day_of(fill.ts_ns - 1);
            assert!(
                !is_weekend(decided) || fill.instrument == id(SHARE),
                "{skipped} {fill:?}"
            );
        }
    }
}

#[test]
fn a_weekend_counts_for_the_drawdown_and_is_no_return_of_its_own() {
    let spec = basket("every = 'year'");
    // The coin falls by half on Saturday and is back on Sunday. Nothing else moves.
    let (sat, sun) = (JAN_31 + 1, JAN_31 + 2);
    let mut events = Vec::new();
    for day in JAN_31 - 4..JAN_31 + 10 {
        if !is_weekend(day) {
            events.push(share(day, dec!(100), dec!(100)));
        }
        let at = |day| {
            if day == sat {
                dec!(25_000)
            } else {
                dec!(50_000)
            }
        };
        events.push(coin(day, at(day - 1), at(day)));
    }
    let events = sorted(events);
    let result = run(&spec, &events);
    // A third of the account, without what the first day cost.
    assert!(
        (result.max_drawdown_pct - 15.0).abs() < 0.2,
        "{}",
        result.max_drawdown_pct
    );
    let off: Vec<i64> = result.coins_only.iter().map(|ts| day_of(*ts)).collect();
    assert_eq!(off, [sat, sun, sat + 7, sun + 7]);
    assert_eq!(result.equity_curve.len(), 14);
    // Ten sessions. From Friday to Monday nothing was lost.
    let returns = result.period_returns();
    assert_eq!(returns.len(), 10);
    assert_eq!(returns[5], 0.0, "{returns:?}");
    assert_eq!(period_count(&events), 10);
    assert_eq!(bars_per_year(&events), 252.0);

    let held = assess(
        &result,
        &events,
        &cfg(costs()),
        Err("none".into()),
        0,
        0,
        vec![],
    )
    .unwrap();
    let held = held.buy_and_hold;
    assert_eq!(held.equity_curve.len(), result.equity_curve.len());
    assert!(
        (held.max_drawdown_pct - 25.0).abs() < 0.2,
        "{}",
        held.max_drawdown_pct
    );
}

#[test]
fn all_returns_together_are_that_of_the_account_also_when_the_test_ends_on_a_weekend() {
    for days in [1, 2, 3, 4, 30, 59, 60, 61, 62, 63, 64, 65] {
        let result = run(&basket("every = 'week'"), &prices(days));
        let product: f64 = result.period_returns().iter().map(|r| 1.0 + r).product();
        let whole = (result.final_equity / result.initial_cash.amount)
            .to_f64()
            .unwrap();
        assert!((product - whole).abs() < 1e-9, "{days}: {product} {whole}");
    }
}

/// Sharpe ratio with one return for each session, as for shares alone. With a return for each day of the week it
/// would be another number.
#[test]
fn quiet_weekends_do_not_change_the_ratios() {
    let mut spec = basket("every = 'month'");
    spec.weights = toml::from_str::<TomlStrategySpec>(&format!(
        "name = 'b'\nkind = 'rebalance'\nevery = 'month'\n[weights]\n{SHARE} = '90%'\n\"{COIN}\" = '1%'"
    ))
    .unwrap()
    .weights;
    // The coin never moves, so the account moves as the share does.
    let events = |weekends: bool| {
        let all = prices(200).into_iter().filter_map(|event| match &event {
            MarketEvent::Bar(b) if b.instrument == id(COIN) => {
                let day = day_of(b.open_ts_ns);
                (weekends || !is_weekend(day)).then(|| coin(day, dec!(50_000), dec!(50_000)))
            }
            _ => Some(event),
        });
        all.collect::<Vec<_>>()
    };
    let (with, without) = (run(&spec, &events(true)), run(&spec, &events(false)));
    assert!(with.equity_curve.len() > without.equity_curve.len());
    assert_eq!(with.final_equity, without.final_equity);
    assert_eq!(with.period_returns(), without.period_returns());
    assert_eq!(with.sharpe, without.sharpe);
    assert_eq!(with.sortino, without.sortino);
    assert_eq!(with.max_drawdown_pct, without.max_drawdown_pct);
}

#[test]
fn paper_trading_makes_the_same_orders_at_the_same_charges() {
    for rule in [
        "every = 'week'",
        "every = 'month'\ndrift = '2%'",
        "drift = '1%'",
    ] {
        let (spec, events) = (basket(rule), prices(120));
        let result = run(&spec, &events);
        let mut account = PaperBackplane::open_in_memory().unwrap();
        account
            .deposit(Money::new(dec!(100_000), Currency::USD))
            .unwrap();
        account.set_allow_short(false);
        let mut broker = PaperBroker::new(&mut account, limits(), Currency::USD);
        let mut strategy = spec.clone().build().unwrap();
        let (clock, mut seq) = (SimulatedClock::new(0), 0);
        for event in &events {
            clock.advance_to(event.ts_ns()).unwrap();
            step(strategy.as_mut(), &mut broker, event, &clock, &mut seq).unwrap();
        }
        let mut fills = account.recent_fills(1_000_000).unwrap();
        fills.reverse();
        // By instrument: fills of one day are not listed in the same order.
        let rows = |fills: &[Fill]| {
            let mut rows = BTreeMap::<String, Vec<_>>::new();
            for f in fills {
                let row = (f.side, f.fill_qty, f.fill_price, f.fee);
                rows.entry(f.instrument.to_string()).or_default().push(row);
            }
            rows
        };
        assert!(fills.len() > 10, "{rule}: {}", fills.len());
        assert_eq!(rows(&fills), rows(&result.fills), "{rule}");
    }
}

#[test]
fn the_checks_for_luck_count_sessions() {
    let (spec, events) = (basket("every = 'week'"), prices(400));
    let sessions = period_count(&events);
    assert_eq!(sessions, 286);
    let report = run_cpcv(&spec, &[], &events, &cfg(costs())).unwrap();
    assert_eq!(report.periods, sessions);
    let build = |_: &[MarketEvent]| spec.clone().build();
    let report = run_walk_forward(&events, 0, 143, 57, 57, &cfg(costs()), build).unwrap();
    assert_eq!(report.folds.len(), 2);
    for fold in &report.folds {
        assert_eq!(fold.in_sample.period_returns().len(), 143);
        assert_eq!(fold.out_of_sample.period_returns().len(), 57);
    }
    // The first tested day is the one on which the share is ready, not the coin.
    let (earlier, tested) = split_warmup(events, None, 50);
    let shares = |events: &[MarketEvent]| {
        let own = events.iter().filter(|e| *e.instrument() == id(SHARE));
        own.count()
    };
    assert_eq!(shares(&earlier), 50);
    assert_eq!(shares(&tested), sessions - 50);
}

/// Hours of New York begin at half past, and those of a coin on the hour, so each overlaps two of the other.
#[test]
fn hours_that_overlap_are_not_taken_for_one() {
    let mut events = Vec::new();
    for day in JAN_31 - 2..=JAN_31 {
        for hour in 0..24 {
            let at = day * DAY_NS + hour * HOUR_NS;
            events.push(bar(
                COIN,
                (at, at + HOUR_NS - 1),
                dec!(50_000),
                dec!(50_000),
            ));
        }
        for hour in 0..6 {
            let at = day * DAY_NS + (29 + 2 * hour) * HOUR_NS / 2;
            events.push(bar(SHARE, (at, at + HOUR_NS - 1), dec!(100), dec!(100)));
        }
    }
    let events = sorted(events);
    assert_eq!(period_count(&events), 18);
    assert_eq!(bars_per_year(&events), 252.0 * 7.0);
    let result = run(&basket("every = 'year'"), &events);
    assert_eq!(result.period_returns().len(), 18);
    assert_eq!(result.equity_curve.len(), 72);
}

/// `run` trades on, and says what a backtest refuses.
#[test]
fn run_is_warned_of_what_a_backtest_refuses_and_of_nothing_else() {
    let weekly = basket("every = 'month'").on_bars(BarSize::WEEK);
    let warning = weekly.warning_for_run().unwrap();
    assert!(
        warning.contains("never trade") && warning.contains("--resolution 1d"),
        "{warning}"
    );
    for size in ["1m", "1h", "1d"] {
        let size = BarSize::parse(size).unwrap();
        let usual = basket("every = 'month'").on_bars(size);
        assert_eq!(usual.warning_for_run(), None);
    }

    let both = [id(SHARE), id(COIN)];
    let rules =
        "name = 'r'\nkind = 'rules'\nsize = '10%'\nentry = ['close > 1']\nexit = ['close < 1']\n";
    let spec = |more: &str, ids: &[InstrumentId]| {
        let spec: TomlStrategySpec = toml::from_str(&format!("{rules}{more}")).unwrap();
        spec.with_symbols(ids).on_bars(BarSize::DAY)
    };
    let warning = spec("max_positions = 1", &both).warning_for_run().unwrap();
    assert!(
        warning.contains("max_positions") && warning.contains("before"),
        "{warning}"
    );
    assert_eq!(spec("", &both).warning_for_run(), None);
    for one in both {
        let alone = spec("max_positions = 1", &[one]).on_bars(BarSize::WEEK);
        assert_eq!(alone.warning_for_run(), None);
    }
}

#[test]
fn what_run_would_trade_in_another_way_is_refused() {
    let refused = |spec: TomlStrategySpec| spec.check_symbols().unwrap_err().to_string();
    let weekly = basket("every = 'month'").on_bars(BarSize::WEEK);
    let why = refused(weekly);
    assert!(why.contains("daily or shorter bars"), "{why}");
    basket("every = 'month'").check_symbols().unwrap();

    let both = [id(SHARE), id(COIN)];
    let text = "name = 'r'\nkind = 'rules'\nsize = '10%'\nmax_positions = 1\nentry = ['close > 1']\nexit = ['close < 1']";
    let chooses: TomlStrategySpec = toml::from_str(text).unwrap();
    let why = refused(chooses.clone().with_symbols(&both));
    assert!(why.contains("max_positions"), "{why}");
    for one in both {
        chooses
            .clone()
            .with_symbols(&[one])
            .check_symbols()
            .unwrap();
    }
}
