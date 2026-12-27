//! Strategies that sell short in a backtest: results worked out by hand, and what must hold for any order.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use stockwise_bus::{EventEnvelope, SimulatedClock};
use stockwise_engine::benchmark::assess;
use stockwise_engine::{
    CostModel, DividendSet, EngineError, FillModel, FillTiming, OrderTerms, PortfolioLedger,
    ReplayConfig, ReplayResult, ShortTerms, SimBroker, Strategy, StrategyContext, TomlStrategySpec,
    monte_carlo_bootstrap, run_cpcv, run_replay, run_walk_forward, step,
};
use stockwise_types::{
    Bar, Currency, Dividend, InstrumentId, MarketEvent, Money, OrderIntent, OrderType, Price, Qty,
    RiskLimits, Side, TimeInForce,
};

use Side::{Buy, Sell};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
/// Monday, 6 January 2025, counted from 1970-01-01.
const JAN_6: i64 = 20_094;

fn px(v: Decimal) -> Price {
    Price::try_new(v).unwrap()
}

fn open_ns(day: i64) -> i64 {
    (JAN_6 + day) * DAY_NS + DAY_NS * 29 / 48
}

fn bar_with(symbol: &str, day: i64, open: Decimal, close: Decimal, volume: i64) -> MarketEvent {
    MarketEvent::Bar(Bar {
        instrument: symbol.parse().unwrap(),
        open_ts_ns: open_ns(day),
        close_ts_ns: open_ns(day) + DAY_NS * 13 / 48,
        open: px(open),
        high: px(open.max(close)),
        low: px(open.min(close)),
        close: px(close),
        volume: Decimal::from(volume),
    })
}

fn bar(symbol: &str, day: i64, open: Decimal, close: Decimal) -> MarketEvent {
    bar_with(symbol, day, open, close, 1_000_000_000)
}

/// Bars of AAPL on days in a row, as open and close.
fn days(rows: &[(i64, i64)]) -> Vec<MarketEvent> {
    let rows = rows.iter().zip(0..);
    rows.map(|((open, close), day)| bar("AAPL", day, (*open).into(), (*close).into()))
        .collect()
}

fn cfg() -> ReplayConfig {
    ReplayConfig {
        initial_cash: Money::new(dec!(100_000), Currency::USD),
        cost_model: CostModel::none(),
        risk_limits: RiskLimits {
            max_order_notional: dec!(100_000_000),
            max_position_weight_pct: dec!(1000),
            max_daily_loss: dec!(100_000_000),
            kill_switch_armed: false,
        },
        allow_short: false,
        fill_timing: FillTiming::NextOpen,
        fill_model: FillModel::Fixed,
        dividends: DividendSet::default(),
    }
}

/// 36.5% a year, so 0.1% of the value for a night.
fn spec(body: &str) -> TomlStrategySpec {
    let text = format!("name = \"s\"\nside = \"short\"\nborrow_rate = \"36.5%\"\n{body}");
    let spec: TomlStrategySpec = toml::from_str(&text).unwrap();
    spec.for_backtest()
}

/// Sells short after a close above 109 and buys back after one below 91.
fn simple(more: &str) -> TomlStrategySpec {
    spec(&format!(
        "kind = \"rules\"\nentry = [\"close > 109\"]\nexit = [\"close < 91\"]\n{more}"
    ))
}

fn test_with(spec: &TomlStrategySpec, events: &[MarketEvent], cfg: &ReplayConfig) -> ReplayResult {
    let mut strategy = spec.clone().build().unwrap();
    run_replay(strategy.as_mut(), events, &spec.config(cfg).unwrap()).unwrap()
}

fn test(spec: &TomlStrategySpec, events: &[MarketEvent]) -> ReplayResult {
    test_with(spec, events, &cfg())
}

/// Day, side, quantity and price of each fill.
fn fills(result: &ReplayResult) -> Vec<(i64, Side, Decimal, Decimal)> {
    let fill = |f: &stockwise_types::Fill| {
        (
            f.ts_ns.div_euclid(DAY_NS) - JAN_6,
            f.side,
            f.fill_qty.as_decimal(),
            f.fill_price.as_decimal(),
        )
    };
    result.fills.iter().map(fill).collect()
}

fn borrow_cost(result: &ReplayResult) -> Decimal {
    result.short.as_ref().unwrap().borrow_cost
}

#[test]
fn a_fall_earns_the_difference_less_the_cost_of_every_night() {
    let result = test(
        &simple("order_qty = \"100\""),
        &days(&[(100, 110), (108, 105), (100, 90), (92, 95), (95, 96)]),
    );
    assert_eq!(
        fills(&result),
        [
            (1, Sell, dec!(100), dec!(108)),
            (3, Buy, dec!(100), dec!(92))
        ]
    );
    // One night at 105 and one at 90. None before the sale, and none after the purchase.
    assert_eq!(borrow_cost(&result), dec!(19.5));
    assert_eq!(result.final_equity, dec!(101_580.5));
    assert_eq!((result.trades, result.winning_trades), (1, 1));
    // It is part of the account's value on the morning after each night.
    let values: Vec<_> = result.equity_curve.iter().map(|p| p.1).collect();
    assert_eq!(values[1], dec!(100_300));
    assert_eq!(values[2], dec!(101_789.5));
}

#[test]
fn a_rise_loses_and_the_loss_counts_the_borrowing() {
    // Buys back after two bars, 5 higher, for a gain of nothing but the cost.
    let result = test(
        &simple("order_qty = \"10\"\nexit_after_bars = 2"),
        &days(&[(100, 110), (100, 100), (100, 100), (100, 100), (100, 100)]),
    );
    assert_eq!(
        fills(&result),
        [
            (1, Sell, dec!(10), dec!(100)),
            (3, Buy, dec!(10), dec!(100))
        ]
    );
    // Without its cost the trade would have come out even.
    assert_eq!((result.trades, result.winning_trades), (1, 0));
    assert_eq!(result.final_equity, dec!(99_998));
}

#[test]
fn a_stop_and_a_target_from_the_price_of_the_sale_are_turned_around() {
    // Sold at 100: the stop is 110, the target 90. Both are bought back at the next open.
    let exits = "order_qty = \"10\"\nstop_loss_pct = \"10\"\ntake_profit_pct = \"10\"";
    let strategy = || simple(exits).without_exit();
    let sold = (1, Sell, dec!(10), dec!(100));
    let start = [(100, 110), (100, 101)];
    for (rest, price) in [
        ([(101, 109), (109, 110), (112, 105)], dec!(112)),
        ([(101, 91), (91, 90), (93, 95)], dec!(93)),
    ] {
        let result = test(&strategy(), &days(&[&start[..], &rest[..]].concat()));
        assert_eq!(fills(&result), [sold, (4, Buy, dec!(10), price)]);
    }
}

#[test]
fn a_weekend_costs_three_nights() {
    let friday = 4;
    let events = vec![
        bar("AAPL", friday - 1, dec!(100), dec!(110)),
        bar("AAPL", friday, dec!(100), dec!(100)),
        bar("AAPL", friday + 3, dec!(100), dec!(100)),
    ];
    let result = test(&simple("order_qty = \"10\""), &events);
    assert_eq!(borrow_cost(&result), dec!(3));
}

#[test]
fn both_sides_pay_their_own_charges_and_slippage() {
    let events = [(100, 110), (100, 100), (100, 90), (100, 100)];
    let events: Vec<_> = (0..)
        .zip(events)
        .map(|(day, (o, c)): (i64, (i64, i64))| bar("VOD.L", day, o.into(), c.into()))
        .collect();
    let cfg = ReplayConfig {
        initial_cash: Money::new(dec!(100_000), Currency::GBP),
        cost_model: CostModel::uk_shares(),
        ..cfg()
    };
    let result = test_with(&simple("order_qty = \"100\""), &events, &cfg);
    let [sold, bought] = &result.fills[..] else {
        panic!("{:?}", result.fills);
    };
    // 0.1% of slippage against the order on each side.
    assert_eq!(sold.fill_price.as_decimal(), dec!(99.9));
    assert_eq!(bought.fill_price.as_decimal(), dec!(100.1));
    // 0.25% on each side, and 0.5% stamp duty on the purchase only.
    assert_eq!(sold.fee.amount, dec!(24.98));
    assert_eq!(bought.fee.amount, dec!(75.08));
    let borrowed = dec!(10) + dec!(9);
    let want = dec!(100_000) - dec!(20) - dec!(24.98) - dec!(75.08) - borrowed;
    assert_eq!(result.final_equity, want);
}

#[test]
fn a_dividend_is_owed_to_the_lender() {
    let mut cfg = cfg();
    cfg.dividends = DividendSet::new(true);
    let paid = Dividend {
        instrument: "AAPL".parse().unwrap(),
        ex_ns: open_ns(2),
        amount: dec!(1.5),
    };
    cfg.dividends
        .add(&paid.instrument.clone(), vec![paid], true);
    let events = days(&[(100, 110), (100, 100), (100, 100), (100, 90), (100, 100)]);
    let result = test_with(&simple("order_qty = \"10\""), &events, &cfg);
    assert_eq!(result.total_dividends, dec!(-15));
    // Nights at 100, 100 and 90.
    assert_eq!(borrow_cost(&result), dec!(2.9));
    assert_eq!(result.final_equity, dec!(100_000) - dec!(15) - dec!(2.9));
    assert_eq!(result.winning_trades, 0);
}

/// Prices are given in the shares of today, so a split changes the number of shares and nothing else.
#[test]
fn a_split_changes_no_result() {
    let rows = [(100, 110), (108, 105), (100, 90), (92, 95)];
    let old = test(&simple("order_qty = \"100\""), &days(&rows));
    let new: Vec<_> = (0..)
        .zip(rows)
        .map(|(day, (o, c)): (i64, (i64, i64))| {
            bar(
                "AAPL",
                day,
                Decimal::from(o) / dec!(10),
                Decimal::from(c) / dec!(10),
            )
        })
        .collect();
    let rules = spec(
        "kind = \"rules\"\nentry = [\"close > 10.9\"]\nexit = [\"close < 9.1\"]\norder_qty = \"1000\"",
    );
    let new = test(&rules, &new);
    assert_eq!(new.final_equity, old.final_equity);
    assert_eq!(borrow_cost(&new), borrow_cost(&old));
}

#[test]
fn the_built_in_kinds_trade_the_opposite_signals() {
    // Falls for a while, then rises.
    let closes = [10, 11, 12, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 4, 5, 6, 7];
    let rows: Vec<_> = closes.iter().map(|c| (c * 10, c * 10)).collect();
    for body in [
        "kind = \"sma_cross\"\nfast = 2\nslow = 4",
        "kind = \"breakout\"\nlookback = 3",
    ] {
        let body = format!("{body}\norder_qty = \"10\"");
        let short = fills(&test(&spec(&body), &days(&rows)));
        assert_eq!(short.len(), 2, "{body}: {short:?}");
        assert_eq!((short[0].1, short[1].1), (Sell, Buy));
        assert!(
            short[0].3 > short[1].3,
            "sold high and bought low: {short:?}"
        );
    }
    let rsi =
        "kind = \"rsi_reversion\"\nperiod = 2\noversold = 20\noverbought = 80\norder_qty = \"10\"";
    let short = fills(&test(&spec(rsi), &days(&rows)));
    assert_eq!((short[0].1, short[1].1), (Sell, Buy), "{short:?}");
}

#[test]
fn a_trailing_stop_follows_the_lowest_close_and_buys_back_above_it() {
    let rows = [
        (100, 110),
        (100, 100),
        // The stop comes down to 88 with this close, and stays there.
        (90, 80),
        (85, 87),
        (87, 89),
        (90, 90),
    ];
    let result = test(
        &simple("order_qty = \"10\"\ntrailing_stop_pct = \"10\"").without_exit(),
        &days(&rows),
    );
    assert_eq!(
        fills(&result),
        [(1, Sell, dec!(10), dec!(100)), (5, Buy, dec!(10), dec!(90))]
    );
    // ATR of 10 on a day that moved by it: twice that above the lowest close.
    let rows = [
        (100, 110),
        (110, 100),
        (100, 90),
        (90, 100),
        (100, 109),
        (110, 111),
        (112, 112),
    ];
    let atr = "order_qty = \"10\"\natr_stop_mult = 2.0\natr_period = 2";
    let result = test(&simple(atr).without_exit(), &days(&rows));
    let got = fills(&result);
    assert_eq!((got[0].0, got[0].1), (1, Sell));
    assert_eq!((got[1].0, got[1].1), (6, Buy), "{got:?}");
}

trait WithoutExit {
    fn without_exit(self) -> Self;
}

impl WithoutExit for TomlStrategySpec {
    /// The same with an exit that never comes.
    fn without_exit(mut self) -> Self {
        let never: TomlStrategySpec = toml::from_str(
            "name = \"x\"\nkind = \"rules\"\nentry = [\"close > 1\"]\nexit = [\"close < 0\"]\norder_qty = \"1\"",
        )
        .unwrap();
        self.exit = never.exit;
        self
    }
}

#[test]
fn sizes_come_from_the_account_and_from_the_stop() {
    let rows = days(&[(100, 125), (125, 125)]);
    // A quarter of 100,000 at 125.
    let result = test(&simple("size = \"25%\""), &rows);
    assert_eq!(fills(&result)[0].2, dec!(200));
    // A rise of 10% of 125 loses 1% of 100,000 with 80 shares.
    let result = test(
        &simple("risk_per_trade = \"1%\"\ntrailing_stop_pct = \"10\""),
        &rows,
    );
    assert_eq!(fills(&result)[0].2, dec!(80));
    // All of the account keeps 5% back for the open of the next day.
    let result = test(&simple("size = \"100%\""), &rows);
    assert_eq!(fills(&result)[0].2, dec!(760));
}

/// The proceeds of a sale pay for nothing: together the shares owed are worth no more than the account.
#[test]
fn no_more_is_owed_than_the_account_is_worth() {
    let rows = days(&[(100, 110), (100, 100), (100, 100)]);
    let result = test(&simple("order_qty = \"5000\""), &rows);
    assert_eq!(fills(&result)[0].2, dec!(1000));
    assert_eq!(result.rejected_orders, 1);

    let mut events = Vec::new();
    for day in 0..4 {
        for symbol in ["AAPL", "MSFT"] {
            let close = if day == 0 { dec!(110) } else { dec!(100) };
            events.push(bar(symbol, day, dec!(100), close));
        }
    }
    let result = test(&simple("order_qty = \"600\""), &events);
    let got = fills(&result);
    assert_eq!((got[0].2, got[1].2), (dec!(600), dec!(400)), "{got:?}");

    // Slippage and charges count: 0.05% of the price is lost with each share.
    let costs = ReplayConfig {
        cost_model: CostModel::us_zero(),
        ..cfg()
    };
    let rows = days(&[(100, 110), (100, 100)]);
    let result = test_with(&simple("order_qty = \"5000\""), &rows, &costs);
    assert_eq!(fills(&result)[0].2, dec!(999));
}

#[test]
fn everything_is_bought_back_when_the_account_cannot_cover_the_loss() {
    let hold = simple("order_qty = \"900\"").without_exit();
    // At 160 the account is worth 46,000 and owes 144,000, more than 30%. At 165 it is not.
    let rows = [
        (100, 110),
        (100, 100),
        (150, 160),
        (160, 165),
        (170, 105),
        (105, 105),
    ];
    let free = "0.0001%";
    let hold = TomlStrategySpec {
        borrow_rate: Some(free.into()),
        ..hold
    };
    let result = test(&hold, &days(&rows));
    assert_eq!(
        fills(&result),
        [
            (1, Sell, dec!(900), dec!(100)),
            (4, Buy, dec!(900), dec!(170))
        ]
    );
    let short = result.short.unwrap();
    let [cover] = &short.forced_covers[..] else {
        panic!("{:?}", short.forced_covers);
    };
    assert_eq!(cover.owed, dec!(148_500));
    assert_eq!(cover.equity.round_dp(0), dec!(41_500));
    assert_eq!(result.final_equity.round_dp(0), dec!(37_000));
    assert_eq!(result.rejected_orders, 0);

    // A jump can cost more than there is. The result says so and nothing can be opened after it.
    let rows = [
        (100, 110),
        (100, 100),
        (300, 300),
        (310, 110),
        (110, 110),
        (110, 110),
    ];
    let result = test(&hold, &days(&rows));
    assert_eq!(fills(&result).len(), 2);
    assert_eq!(result.final_equity.round_dp(0), dec!(-89_000));
    assert!(result.total_return_pct < -188.0 && result.max_drawdown_pct <= 100.0);
    assert!(result.rejected_orders > 0);
}

/// The volume can spread a forced purchase over days, and the strategy cannot get in its way.
#[test]
fn a_forced_purchase_goes_on_until_all_is_bought() {
    let hold = simple("order_qty = \"900\"").without_exit();
    let prices = [
        (100, 110),
        (100, 100),
        (165, 165),
        (165, 165),
        (165, 165),
        (165, 165),
    ];
    let events: Vec<_> = (0..)
        .zip(prices)
        .map(|(day, (o, c)): (i64, (i64, i64))| {
            let volume = if day < 3 { 1_000_000 } else { 4_000 };
            bar_with("AAPL", day, o.into(), c.into(), volume)
        })
        .collect();
    let cfg = ReplayConfig {
        fill_model: FillModel::default(),
        ..cfg()
    };
    let result = test_with(&hold, &events, &cfg);
    let got: Vec<_> = fills(&result).iter().map(|f| (f.0, f.1, f.2)).collect();
    assert_eq!(
        got,
        [
            (1, Sell, dec!(900)),
            (3, Buy, dec!(400)),
            (4, Buy, dec!(400)),
            (5, Buy, dec!(100))
        ]
    );
    assert_eq!(result.trades, 1);
    assert_eq!(result.short.unwrap().forced_covers.len(), 1);

    // A stop that fires at the same close buys the same, and then nobody has to force it.
    let stops = simple("order_qty = \"900\"\ntrailing_stop_pct = \"50\"").without_exit();
    let result = test_with(&stops, &events, &cfg);
    let own: Vec<_> = fills(&result).iter().map(|f| (f.0, f.1, f.2)).collect();
    assert_eq!(own, got);
    assert!(result.short.unwrap().forced_covers.is_empty());
}

/// A strategy can send a purchase that ends without a share, or take back the one of the account. Neither keeps
/// the shares owed.
#[test]
fn a_strategy_cannot_get_out_of_a_forced_purchase() {
    let prices = [
        (100, 100),
        (100, 100),
        (165, 165),
        (165, 165),
        (165, 165),
        (165, 165),
    ];
    let events: Vec<_> = (0..)
        .zip(prices)
        .map(|(day, (o, c)): (i64, (i64, i64))| {
            let volume = if day < 3 { 1_000_000 } else { 4_000 };
            bar_with("AAPL", day, o.into(), c.into(), volume)
        })
        .collect();
    let id: InstrumentId = "AAPL".parse().unwrap();
    let order = |name: &str, side, tif| OrderIntent::Submit {
        client_order_id: name.into(),
        instrument: id.clone(),
        side,
        qty: Qty::new(dec!(900)),
        order_type: OrderType::Market,
        tif,
    };
    let cfg = ReplayConfig {
        fill_model: FillModel::default(),
        ..cfg()
    };
    let cfg = simple("order_qty = \"1\"").config(&cfg).unwrap();
    let run = |more: Vec<(usize, OrderIntent)>| {
        let mut orders = vec![(0, order("sale", Sell, TimeInForce::Day))];
        orders.extend(more);
        run_replay(&mut Script(orders, 0), &events, &cfg).unwrap()
    };
    let bought = |result: &ReplayResult| -> Vec<(i64, Decimal)> {
        let bought = fills(result).into_iter().filter(|f| f.1 == Buy);
        bought.map(|f| (f.0, f.2)).collect()
    };
    let alone = run(Vec::new());
    let want = [(3, dec!(400)), (4, dec!(400)), (5, dec!(100))];
    assert_eq!(bought(&alone), want);
    let forced = alone.fills[1].client_order_id.clone();
    // The volume of day 3 is too small for all or nothing.
    let whole = run(vec![(2, order("whole", Buy, TimeInForce::Fok))]);
    assert_eq!(bought(&whole), want);
    let cancelled = run(vec![(
        3,
        OrderIntent::Cancel {
            client_order_id: forced,
            instrument: id.clone(),
        },
    )]);
    assert_eq!(bought(&cancelled), want);
    assert_eq!(cancelled.rejected_orders, alone.rejected_orders + 1);
}

/// The rise comes with the last close, so no open is left to buy at.
#[test]
fn a_loss_that_shows_at_the_last_close_is_told() {
    let hold = simple("order_qty = \"900\"").without_exit();
    let events = days(&[(100, 110), (100, 100), (100, 175)]);
    let result = test(&hold, &events);
    let short = result.short.as_ref().unwrap();
    assert!(short.forced_covers.is_empty() && short.ends_uncovered);
    let own = hold.config(&cfg()).unwrap();
    let about = assess(&result, &events, &own, Err("none".into()), 0, 0, Vec::new()).unwrap();
    let told = |w: &String| w.contains("at the last close the account was worth less than 30%");
    assert_eq!(about.warnings.iter().filter(|w| told(w)).count(), 1);
    // One close earlier it is bought back, and nothing is left to tell.
    let events = days(&[(100, 110), (100, 100), (100, 175), (175, 175)]);
    let short = test(&hold, &events).short.unwrap();
    assert!(short.forced_covers.len() == 1 && !short.ends_uncovered);
}

/// MSFT has no prices after the third day. What is owed of it still costs money and counts, and the report says
/// that it could not be bought back.
#[test]
fn a_share_whose_prices_end_is_still_owed() {
    let mut events = Vec::new();
    let rows = [
        (dec!(100), dec!(100)),
        (dec!(100), dec!(100)),
        (dec!(165), dec!(165)),
    ];
    for day in 0..8 {
        let close = if day == 4 { dec!(110) } else { dec!(100) };
        events.push(bar("AAPL", day, dec!(100), close));
        if let Some((open, close)) = rows.get(usize::try_from(day).unwrap()) {
            let close = if day == 0 { dec!(110) } else { *close };
            events.push(bar("MSFT", day, *open, close));
        }
    }
    let hold = simple("order_qty = \"900\"").without_exit();
    let result = test(&hold, &events);
    let got = fills(&result);
    assert_eq!(got, [(1, Sell, dec!(900), dec!(100))]);
    // One night at 100 and then five at 165, up to the last open.
    assert_eq!(borrow_cost(&result), dec!(90) + dec!(148.5) * dec!(5));
    // The account is not worth enough for AAPL, and says so instead of leaving the signal out.
    assert_eq!(result.rejected_orders, 1);
    let own = hold.config(&cfg()).unwrap();
    let about = assess(&result, &events, &own, Err("none".into()), 0, 0, Vec::new()).unwrap();
    let told = |what: &str| about.warnings.iter().any(|w| w.contains(what));
    assert!(
        told("900 of MSFT could not be bought back"),
        "{:?}",
        about.warnings
    );
}

/// Of two shares that close together only the value of both counts.
#[test]
fn the_account_is_judged_when_every_close_is_known() {
    let mut events = Vec::new();
    let rows = [(110, 110), (100, 100), (160, 140), (170, 60), (170, 60)];
    for (day, (a, m)) in (0..).zip(rows) {
        let open = |now: i64| {
            if day < 2 {
                dec!(100)
            } else {
                Decimal::from(now)
            }
        };
        events.push(bar("AAPL", day, open(a), a.into()));
        // MSFT closes an hour later.
        let MarketEvent::Bar(late) = bar("MSFT", day, open(m), m.into()) else {
            unreachable!()
        };
        events.push(MarketEvent::Bar(Bar {
            close_ts_ns: late.close_ts_ns + DAY_NS / 24,
            ..late
        }));
    }
    let result = test(&simple("order_qty = \"500\"").without_exit(), &events);
    assert_eq!(fills(&result).len(), 2, "{:?}", fills(&result));
    assert!(result.short.unwrap().forced_covers.is_empty());
}

#[test]
fn the_risk_limits_hold_for_short_sales() {
    let rows = days(&[(100, 110), (100, 100), (100, 100)]);
    let limited = |change: fn(&mut RiskLimits)| {
        let mut cfg = cfg();
        change(&mut cfg.risk_limits);
        test_with(&simple("order_qty = \"300\""), &rows, &cfg)
    };
    for (what, change) in [
        (
            "kill switch",
            (|r| r.kill_switch_armed = true) as fn(&mut RiskLimits),
        ),
        ("weight", |r| r.max_position_weight_pct = dec!(25)),
        ("notional", |r| r.max_order_notional = dec!(20_000)),
    ] {
        let result = limited(change);
        assert!(result.fills.is_empty(), "{what}: {:?}", result.fills);
        assert_eq!(result.rejected_orders, 1, "{what}");
    }
    assert_eq!(limited(|_| ()).fills.len(), 1);

    // AAPL loses 6,000 on the day on whose close MSFT gives its signal. MSFT is due the same day in the
    // second row, where nothing has been lost yet.
    let mut cfg = cfg();
    cfg.risk_limits.max_daily_loss = dec!(5_000);
    let two = |msft: [(i64, i64); 4]| -> Vec<MarketEvent> {
        let aapl = [(100, 110), (100, 100), (100, 120), (120, 120)];
        let rows = aapl.into_iter().zip(msft).zip(0..);
        rows.flat_map(|((a, m), day)| {
            let one = |name, (o, c): (i64, i64)| bar(name, day, o.into(), c.into());
            [one("AAPL", a), one("MSFT", m)]
        })
        .collect()
    };
    let result = test_with(
        &simple("order_qty = \"300\""),
        &two([(100, 100), (100, 100), (100, 110), (110, 110)]),
        &cfg,
    );
    assert_eq!(result.fills.len(), 1, "{:?}", result.reject_reasons);
    assert!(result.reject_reasons.keys().any(|r| r.contains("daily")));
    let result = test_with(
        &simple("order_qty = \"300\""),
        &two([(100, 110), (100, 100), (100, 100), (100, 100)]),
        &cfg,
    );
    assert_eq!(result.fills.len(), 2);
}

/// Sends its orders after the close of the given days.
struct Script(Vec<(usize, OrderIntent)>, usize);

impl Strategy for Script {
    fn name(&self) -> &str {
        "script"
    }

    fn on_event(
        &mut self,
        _: &EventEnvelope<MarketEvent>,
        _: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        self.1 += 1;
        let now = self.0.iter().filter(|(at, _)| at + 1 == self.1);
        now.map(|(_, order)| order.clone()).collect()
    }
}

/// Whatever is ordered: nothing is ever owned, and right after a sale no more is owed than the account is worth.
#[test]
fn random_orders_never_own_shares_and_never_owe_more_than_the_account() {
    let mut seed = 7_u64;
    let mut below = |n: i64| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (seed >> 33) as i64 % n
    };
    let (mut sales, mut covers) = (0, 0);
    for round in 0..400 {
        let weekly = round % 2 == 1;
        let names = ["AAPL", "MSFT"];
        let mut price = [dec!(100); 2];
        let (mut events, mut orders) = (Vec::new(), Vec::new());
        for day in 0..12 {
            for (name, price) in names.iter().zip(&mut price) {
                let mut near =
                    |p: Decimal| (p * Decimal::from(80 + below(51)) / dec!(100)).round_dp(2);
                let open = near(*price);
                *price = near(open).max(dec!(1));
                let n = if weekly { 7 * day } else { day };
                let mut event = bar_with(name, n, open.max(dec!(1)), *price, 20_000);
                if let (true, MarketEvent::Bar(bar)) = (weekly, &mut event) {
                    bar.close_ts_ns += 4 * DAY_NS;
                }
                events.push(event);
                let kind = [
                    OrderType::Market,
                    OrderType::Limit {
                        price: px(open.max(dec!(1))),
                    },
                ];
                orders.push((
                    events.len() - 1,
                    OrderIntent::Submit {
                        client_order_id: format!("o{}", events.len()),
                        instrument: name.parse().unwrap(),
                        side: if below(3) < 2 { Sell } else { Buy },
                        qty: Qty::new(Decimal::from(1 + below(1_500))),
                        order_type: kind[usize::from(below(4) == 0)],
                        tif: [TimeInForce::Ioc, TimeInForce::Gtc][usize::from(below(3) == 0)],
                    },
                ));
            }
        }
        let mut cfg = cfg();
        cfg.cost_model = CostModel {
            short: Some(ShortTerms {
                borrow_rate_pct: dec!(20),
            }),
            ..CostModel::us_zero()
        };
        cfg.fill_model = FillModel::default();
        let result = run_replay(&mut Script(orders, 0), &events, &cfg).unwrap();
        let (mut held, mut cash) = ([dec!(0); 2], dec!(100_000));
        let mut paid = result.short.as_ref().unwrap().payments.iter().peekable();
        let bar_of = |name: &InstrumentId, ts_ns: i64| {
            let bars = events.iter().filter_map(|e| match e {
                MarketEvent::Bar(bar) => Some(bar),
                _ => None,
            });
            let mut bars = bars.filter(|b| b.instrument == *name && b.open_ts_ns <= ts_ns);
            bars.next_back().unwrap()
        };
        for (n, fill) in result.fills.iter().enumerate() {
            while let Some(cost) = paid.next_if(|p| p.fills_before <= n) {
                assert!(cost.cash < dec!(0) && cost.qty < dec!(0));
                cash += cost.cash;
            }
            let own = usize::from(fill.instrument != names[0].parse().unwrap());
            let signed = fill.side.sign() * fill.fill_qty.as_decimal();
            held[own] += signed;
            cash -= signed * fill.fill_price.as_decimal() + fill.fee.amount;
            assert!(held[own] <= dec!(0), "owns {held:?} after {fill:?}");
            if fill.side == Buy {
                covers += 1;
                continue;
            }
            sales += 1;
            let open = |n: usize| {
                bar_of(&names[n].parse().unwrap(), fill.ts_ns)
                    .open
                    .as_decimal()
            };
            let owed = -held[0] * open(0) - held[1] * open(1);
            assert!(
                cash - owed >= owed,
                "worth {} and owes {owed}: {fill:?}",
                cash - owed
            );
        }
    }
    assert!(
        sales > 1_000 && covers > 500,
        "{sales} sales, {covers} purchases"
    );
}

/// 300 days of a share that falls and swings.
fn falling() -> Vec<MarketEvent> {
    let mut seed = 11_u64;
    let mut price = dec!(400);
    (0..300)
        .map(|day| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let change = Decimal::from((seed >> 33) as i64 % 61 - 32) / dec!(1000);
            let open = price;
            price = (price * (dec!(1) + change)).round_dp(2);
            bar("AAPL", day, open, price)
        })
        .collect()
}

#[test]
fn the_comparisons_and_the_checks_for_luck_test_the_same_short_strategy() {
    let events = falling();
    let short = spec("kind = \"sma_cross\"\nfast = 3\nslow = 12\nsize = \"50%\"");
    let own = short.config(&cfg()).unwrap();
    let result = test(&short, &events);
    assert!(result.trades > 5);
    let none = Err("no index".to_string());
    let about = assess(&result, &events, &own, none, 12, 0, Vec::new()).unwrap();
    assert!(
        about.buy_and_hold.total_return_pct < 0.0,
        "it buys and holds"
    );
    assert!(about.timing_confidence.is_some());
    assert!(about.exposure.avg_cash_used_pct > 5.0 && about.exposure.avg_cash_used_pct < 60.0);
    assert!(about.warnings.iter().any(|w| w.contains("sells short")));
    assert!(
        about
            .warnings
            .iter()
            .any(|w| w.contains("not all dividends"))
    );

    let folds = run_walk_forward(&events, 0, 100, 50, 50, &own, |before| {
        short.build_warm(before, own.initial_cash)
    })
    .unwrap();
    let mut windows = folds.folds.iter().map(|f| &f.out_of_sample);
    assert!(windows.clone().any(|r| !r.fills.is_empty()));
    assert!(windows.all(|r| r.fills.first().is_none_or(|f| f.side == Sell)));

    // From a configuration that knows nothing of selling short, as a comparison of several has it.
    let tried = run_cpcv(&short, &[], &events, &cfg()).unwrap();
    assert!(tried.trials.len() > 3);
    assert_eq!(tried.trials[0].total_return_pct, result.total_return_pct);
    assert!(tried.trials.iter().all(|t| t.params.contains("side=short")));

    let drawn = monte_carlo_bootstrap(&result.period_returns()[1..], 200, 42).unwrap();
    assert!(drawn.return_p5_pct < drawn.return_p95_pct);
}

#[test]
fn what_cannot_be_is_refused_with_a_reason() {
    let refused = |spec: Result<_, EngineError>| match spec {
        Err(e) => e.to_string(),
        Ok(_) => panic!("not refused"),
    };
    let parse = |text: &str| toml::from_str::<TomlStrategySpec>(text).unwrap();
    let rules = "name = \"s\"\nkind = \"breakout\"\norder_qty = \"1\"\n";
    let short = format!("{rules}side = \"short\"\n");
    let why = refused(parse(&short).for_backtest().build().map(|_| ()));
    assert!(why.contains("needs borrow_rate"), "{why}");
    let why = refused(
        parse(&format!("{rules}borrow_rate = \"3%\""))
            .build()
            .map(|_| ()),
    );
    assert!(why.contains("no effect"), "{why}");
    let why = refused(
        parse(&format!("{rules}side = \"both\""))
            .build()
            .map(|_| ()),
    );
    assert!(why.contains("not supported"), "{why}");
    let basket = "name = \"b\"\nkind = \"rebalance\"\nevery = \"month\"\nside = \"short\"\nborrow_rate = \"3%\"";
    let why = refused(parse(basket).for_backtest().build().map(|_| ()));
    assert!(why.contains("basket"), "{why}");

    let mut at_close = cfg();
    at_close.fill_timing = FillTiming::SameClose;
    let rules = simple("order_qty = \"1\"");
    let own = rules.config(&at_close).unwrap();
    let mut strategy = rules.build().unwrap();
    let why = refused(run_replay(strategy.as_mut(), &days(&[(1, 1)]), &own).map(|_| ()));
    assert!(why.contains("--fill close"), "{why}");

    // Everything but a backtest builds a strategy without asking for one.
    let good = parse(&format!("{short}borrow_rate = \"3%\""));
    let why = refused(good.clone().build().map(|_| ()));
    assert!(why.contains("backtests only"), "{why}");

    // India, in the symbols and once more in the bars.
    let good = good.for_backtest();
    for name in ["RELIANCE.NS", "BSE:INFY", "TCS.BO"] {
        let one = good.clone().with_symbols(&[name.parse().unwrap()]);
        let why = refused(one.check_symbols());
        assert!(why.contains("same day"), "{why}");
        let events = [bar(name, 0, dec!(100), dec!(100))];
        let mut strategy = one.clone().build().unwrap();
        let why = refused(
            run_replay(strategy.as_mut(), &events, &one.config(&cfg()).unwrap()).map(|_| ()),
        );
        assert!(why.contains("same day"), "{why}");
    }
    assert!(
        good.with_symbols(&["AAPL".parse().unwrap()])
            .check_symbols()
            .is_ok()
    );
}

/// The bars of whole weeks, from Monday's open to Friday's close.
fn weeks(rows: &[(i64, i64)]) -> Vec<MarketEvent> {
    let week = |((open, close), n): (&(i64, i64), i64)| {
        let MarketEvent::Bar(day) = bar("AAPL", 7 * n, (*open).into(), (*close).into()) else {
            unreachable!()
        };
        MarketEvent::Bar(Bar {
            close_ts_ns: day.close_ts_ns + 4 * DAY_NS,
            ..day
        })
    };
    rows.iter().zip(0..).map(week).collect()
}

/// A week costs seven nights: four until its close and three over the weekend. Nothing is left out at the end
/// of the test, and the day of the purchase costs nothing.
#[test]
fn weekly_bars_pay_for_every_night_and_for_a_dividend_inside_the_week() {
    let rows = [(100, 110), (100, 98), (99, 90), (92, 92)];
    let result = test(&simple("order_qty = \"10\""), &weeks(&rows));
    assert_eq!(
        fills(&result),
        [
            (7, Sell, dec!(10), dec!(100)),
            (21, Buy, dec!(10), dec!(92))
        ]
    );
    // 0.1% of the value a night: seven at 98 and seven at 90.
    assert_eq!(borrow_cost(&result), dec!(6.86) + dec!(6.3));
    assert_eq!(result.final_equity, dec!(100_080) - dec!(13.16));

    // Still owed at the last close, that week costs its four nights.
    let open = test(&simple("order_qty = \"10\""), &weeks(&rows[..2]));
    assert_eq!(borrow_cost(&open), dec!(3.92));
    assert_eq!(open.final_equity, dec!(100_020) - dec!(3.92));

    // The ex-date is the Wednesday of the week after the sale, and then one of a week that owes nothing.
    let mut cfg = cfg();
    cfg.dividends = DividendSet::new(true);
    let id: InstrumentId = "AAPL".parse().unwrap();
    let paid = |day: i64| Dividend {
        instrument: id.clone(),
        ex_ns: open_ns(day),
        amount: dec!(0.5),
    };
    cfg.dividends
        .add(&id, vec![paid(2), paid(16), paid(23)], true);
    let result = test_with(&simple("order_qty = \"10\""), &weeks(&rows), &cfg);
    assert_eq!(result.total_dividends, dec!(-5));
    assert_eq!(result.final_equity, dec!(100_075) - dec!(13.16));
}

/// Days and weeks of the same prices: the week cannot know the closes inside it, so only its cost of borrowing
/// is a little different, and only by what the price moved in it.
#[test]
fn a_share_that_stands_still_costs_the_same_in_days_and_in_weeks() {
    let daily: Vec<_> = (0..26)
        .filter(|day| day % 7 < 5)
        .map(|day| {
            let close = if day == 4 { dec!(110) } else { dec!(100) };
            bar("AAPL", day, dec!(100), close)
        })
        .collect();
    let hold = simple("order_qty = \"10\"").without_exit();
    let by_day = test(&hold, &daily);
    let by_week = test(
        &hold,
        &weeks(&[(100, 110), (100, 100), (100, 100), (100, 100)]),
    );
    assert_eq!(fills(&by_day), [(7, Sell, dec!(10), dec!(100))]);
    assert_eq!(fills(&by_week), fills(&by_day));
    // From Monday of the second week to Friday of the fourth: 18 nights at 1 a night.
    assert_eq!(borrow_cost(&by_day), dec!(18));
    assert_eq!(borrow_cost(&by_week), dec!(18));
    assert_eq!(by_week.final_equity, by_day.final_equity);
}

/// Hourly bars pay once for a night, however many of them a day has, and the account is judged at each close.
#[test]
fn hourly_bars_pay_once_a_night_and_are_judged_each_hour() {
    let hour_ns = DAY_NS / 24;
    let hours = |rows: &[(i64, i64, i64, i64)]| -> Vec<MarketEvent> {
        let one = |(day, hour, open, close): &(i64, i64, i64, i64)| {
            let MarketEvent::Bar(whole) = bar("AAPL", *day, (*open).into(), (*close).into()) else {
                unreachable!()
            };
            let open_ts_ns = whole.open_ts_ns + hour * hour_ns;
            MarketEvent::Bar(Bar {
                open_ts_ns,
                close_ts_ns: open_ts_ns + hour_ns - 1,
                ..whole
            })
        };
        rows.iter().map(one).collect()
    };
    // Sold in the second hour of Thursday and bought back on Monday morning.
    let result = test(
        &simple("order_qty = \"10\""),
        &hours(&[
            (3, 0, 100, 110),
            (3, 1, 100, 100),
            (3, 2, 100, 102),
            (4, 0, 100, 100),
            (4, 1, 100, 90),
            (7, 0, 95, 95),
            (7, 1, 95, 95),
        ]),
    );
    assert_eq!(
        fills(&result),
        [(3, Sell, dec!(10), dec!(100)), (7, Buy, dec!(10), dec!(95))]
    );
    // One night at 102 and three at 90.
    assert_eq!(borrow_cost(&result), dec!(1.02) + dec!(2.7));

    // At 165 the account cannot cover 900 shares. Daily bars would only show it at the end of the day.
    let hold = simple("order_qty = \"900\"").without_exit();
    let result = test(
        &hold,
        &hours(&[
            (0, 0, 100, 110),
            (0, 1, 100, 100),
            (0, 2, 150, 165),
            (0, 3, 166, 120),
            (0, 4, 120, 120),
        ]),
    );
    assert_eq!(
        fills(&result)[1],
        (0, Buy, dec!(900), dec!(166)),
        "at the open of the next hour"
    );
    assert_eq!(borrow_cost(&result), dec!(0));
}

/// Holidays can leave one trading day of a week. Its bar has no night inside, and the nights until the next one
/// count from that day.
#[test]
fn a_week_with_one_trading_day_pays_for_the_nights_after_it() {
    let mut events = weeks(&[(100, 110)]);
    // Only the Wednesday of the second week, and then whole weeks again.
    events.push(bar("AAPL", 9, dec!(100), dec!(98)));
    for (monday, open, close) in [(14, 99, 90), (21, 92, 92)] {
        let MarketEvent::Bar(day) = bar("AAPL", monday, open.into(), close.into()) else {
            unreachable!()
        };
        events.push(MarketEvent::Bar(Bar {
            close_ts_ns: day.close_ts_ns + 4 * DAY_NS,
            ..day
        }));
    }
    let result = test(&simple("order_qty = \"10\""), &events);
    assert_eq!(
        fills(&result),
        [
            (9, Sell, dec!(10), dec!(100)),
            (21, Buy, dec!(10), dec!(92))
        ]
    );
    // Five nights at 98 from Wednesday to Monday, then seven at 90.
    assert_eq!(borrow_cost(&result), dec!(4.9) + dec!(6.3));
}

/// `step` gives a broker one week after the other, without the opens that a backtest shows it first.
#[test]
fn weeks_bar_by_bar_cost_and_end_the_same_as_in_a_backtest() {
    let mut cfg = cfg();
    cfg.dividends = DividendSet::new(true);
    let id: InstrumentId = "AAPL".parse().unwrap();
    let paid = |day: i64| Dividend {
        instrument: id.clone(),
        ex_ns: open_ns(day),
        amount: dec!(0.5),
    };
    // Inside the week of the sale, at the open of the next one, and inside that.
    let dividends = vec![paid(9), paid(14), paid(16)];
    cfg.dividends.add(&id, dividends, true);
    for (qty, rows, forced) in [
        (10, vec![(100, 110), (100, 98), (99, 90), (92, 92)], 0),
        // The account is worth too little at the second close and is bought back at the third open.
        (900, vec![(100, 110), (100, 175), (180, 185), (185, 185)], 1),
        // A sale that is due in a week that begins with a forced purchase.
        (
            900,
            vec![(100, 110), (100, 175), (180, 110), (110, 90), (90, 90)],
            1,
        ),
    ] {
        let spec = simple(&format!("order_qty = \"{qty}\""));
        let events = weeks(&rows);
        let cfg = spec.config(&cfg).unwrap();
        let mut ledger = PortfolioLedger::new();
        ledger.deposit(cfg.initial_cash).unwrap();
        let terms = OrderTerms::Fixed {
            currency: Currency::USD,
            cost_model: Box::new(cfg.cost_model.clone()),
        };
        let mut broker = SimBroker::new(ledger, cfg.risk_limits, terms, cfg.fill_timing, true)
            .unwrap()
            .with_dividends(&cfg.dividends.dividends)
            .with_fill_model(cfg.fill_model, &[])
            .with_short_terms(cfg.cost_model.short.unwrap());
        let (mut strategy, mut seq) = (spec.clone().build().unwrap(), 0);
        let clock = SimulatedClock::new(events[0].ts_ns());
        for event in &events {
            clock.advance_to(event.ts_ns()).unwrap();
            step(strategy.as_mut(), &mut broker, event, &clock, &mut seq).unwrap();
        }
        let whole = test_with(&spec, &events, &cfg);
        let short = broker.short_summary().unwrap().unwrap();
        assert_eq!(short.borrow_cost, borrow_cost(&whole), "{rows:?}");
        assert_eq!(short.forced_covers.len(), forced, "{rows:?}");
        assert_eq!(whole.short.as_ref().unwrap().forced_covers.len(), forced);
        let paid: Decimal = broker.dividend_payments().iter().map(|p| p.cash).sum();
        assert_eq!(paid, whole.total_dividends, "{rows:?}");
        let ledger = stockwise_engine::Broker::ledger(&broker);
        assert_eq!(ledger.fills, whole.fills, "{rows:?}");
        let prices = stockwise_engine::Broker::last_prices(&broker);
        let worth = ledger.equity(Currency::USD, prices).unwrap();
        assert_eq!(worth, whole.final_equity, "{rows:?}");
    }
}

/// The week of another share can begin on a later day, or go on when this one has no prices any more.
#[test]
fn the_weeks_of_another_share_do_not_change_what_borrowing_costs() {
    let own = weeks(&[(100, 110), (100, 98), (99, 90)]);
    let hold = simple("order_qty = \"10\"").without_exit();
    let alone = test(&hold, &own);
    // Three nights at 98 over the weekend, and four each at the closes of 98 and 90.
    assert_eq!(borrow_cost(&alone), dec!(3.92) + dec!(2.94) + dec!(3.6));
    // MSFT, which is never sold, does not trade on Mondays.
    let other = |from: i64| -> Vec<MarketEvent> {
        let week = |n: i64| {
            let MarketEvent::Bar(day) = bar("MSFT", 7 * n + from, dec!(100), dec!(100)) else {
                unreachable!()
            };
            MarketEvent::Bar(Bar {
                close_ts_ns: day.close_ts_ns + (4 - from) * DAY_NS,
                ..day
            })
        };
        (0..4).map(week).collect()
    };
    for from in [0, 1] {
        let together = [own.clone(), other(from)[..3].to_vec()].concat();
        let result = test(&hold, &together);
        assert_eq!(borrow_cost(&result), borrow_cost(&alone), "{from}");
        assert_eq!(result.final_equity, alone.final_equity, "{from}");
        // One week more without a price of AAPL: seven nights at its last one.
        let longer = [own.clone(), other(from)].concat();
        let result = test(&hold, &longer);
        assert_eq!(
            borrow_cost(&result),
            borrow_cost(&alone) + dec!(6.3),
            "{from}"
        );
    }
}

/// On a quote an order fills at once, and there too a purchase only gives back what is owed.
#[test]
fn a_purchase_on_a_quote_never_owns_a_share() {
    let id: InstrumentId = "AAPL".parse().unwrap();
    let cfg = simple("order_qty = \"1\"").config(&cfg()).unwrap();
    let mut ledger = PortfolioLedger::new();
    ledger.deposit(cfg.initial_cash).unwrap();
    let terms = OrderTerms::Fixed {
        currency: Currency::USD,
        cost_model: Box::new(cfg.cost_model.clone()),
    };
    let mut broker = SimBroker::new(ledger, cfg.risk_limits, terms, cfg.fill_timing, true)
        .unwrap()
        .with_short_terms(cfg.cost_model.short.unwrap());
    let tick = MarketEvent::Tick(stockwise_types::Tick {
        instrument: id.clone(),
        ts_ns: open_ns(0),
        last: px(dec!(100)),
        size: Qty::new(dec!(1000)),
        bid: None,
        ask: None,
        session: stockwise_types::SessionState::Regular,
    });
    stockwise_engine::Broker::on_market(&mut broker, &tick, open_ns(0)).unwrap();
    for (n, (side, qty, owed)) in [
        (Buy, 1, 0),
        (Sell, 10, 10),
        (Buy, 11, 10),
        (Buy, 4, 6),
        (Buy, 6, 0),
    ]
    .into_iter()
    .enumerate()
    {
        let order = OrderIntent::Submit {
            client_order_id: format!("o{n}"),
            instrument: id.clone(),
            side,
            qty: Qty::new(Decimal::from(qty)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        broker.submit(&order, open_ns(0)).unwrap();
        let held = stockwise_engine::Broker::ledger(&broker).position(&id);
        let net = held.map_or(Decimal::ZERO, |p| p.net_qty());
        assert_eq!(net, Decimal::from(-owed), "{side} {qty}");
    }
}

#[test]
fn a_rate_with_a_space_stays_whole_in_the_label() {
    let text = "name='s'\nkind='breakout'\norder_qty='1'\nside='short'\nborrow_rate=' 0.25 % '";
    let spec = TomlStrategySpec::from_toml(text).unwrap();
    assert!(
        spec.params_label()
            .ends_with(" side=short borrow_rate=0.25%")
    );
}

/// The parts of the report for two shares sold short: one bought back, and one still owed at the end.
#[test]
fn the_report_takes_a_short_test_apart_with_the_borrowing_cost_of_each_share() {
    let mut events = days(&[(100, 110), (108, 105), (100, 90), (92, 95), (95, 96)]);
    let other = [(100, 110), (108, 120), (115, 111), (112, 113), (113, 112)];
    for (day, (open, close)) in (0..).zip(other) {
        events.push(bar("MSFT", day, open.into(), close.into()));
    }
    events.sort_by_key(MarketEvent::ts_ns);
    let result = test(&simple("order_qty = \"100\""), &events);
    let ids = ["AAPL", "MSFT"].map(|s| s.parse().unwrap());
    let parts = stockwise_engine::breakdown(&result, &ids, &events).unwrap();

    // Sold for 108 and bought for 92, less one night at 105 and one at 90.
    let [apple, other] = &parts.shares[..] else {
        panic!("{:?}", parts.shares)
    };
    assert_eq!((apple.trades, apple.closed), (1, dec!(1580.5)));
    assert_eq!((apple.open_qty, apple.open), (dec!(0), dec!(0)));
    // Sold for 108 and worth 112 at the end, less the nights at 120, 111 and 113.
    assert_eq!((other.trades, other.closed), (0, dec!(0)));
    assert_eq!((other.open_qty, other.open), (dec!(-100), dec!(-434.4)));
    assert_eq!(result.final_equity, dec!(101_146.1));

    // The purchase is the exit. 105 and 90 were good for it, against 108.
    let [sale] = &parts.sales[..] else {
        panic!("{:?}", parts.sales)
    };
    let reason = sale.reason.as_ref().unwrap();
    assert_eq!(
        (reason.kind, reason.text.as_str()),
        (stockwise_engine::ReasonKind::ExitRule, "close < 91")
    );
    assert_eq!((sale.qty, sale.result), (dec!(100), dec!(1580.5)));
    assert_eq!((sale.best_pct, sale.worst_pct), (dec!(16.67), dec!(0)));
    for fill in &result.fills {
        assert!(result.reasons.contains_key(&fill.client_order_id));
    }
    // A share that rises is a fall of the account.
    assert!((parts.falls[0].depth_pct - result.max_drawdown_pct).abs() < 1e-9);
    assert!(result.max_drawdown_pct > 0.8);
}

#[test]
fn a_position_that_the_broker_closes_is_named_as_that() {
    let events = days(&[(100, 110), (100, 110), (150, 180), (185, 190), (190, 190)]);
    let result = test(&simple("order_qty = \"900\""), &events);
    let ids = ["AAPL".parse().unwrap()];
    let parts = stockwise_engine::breakdown(&result, &ids, &events).unwrap();
    let forced = &parts.reasons[0];
    assert_eq!(
        (forced.kind, forced.sales, forced.with_gain),
        (Some(stockwise_engine::ReasonKind::Forced), 1, 0)
    );
    // It was at 180 against 100.
    assert_eq!(parts.sales[0].worst_pct, dec!(-80));
    let closed: Decimal = parts.shares.iter().map(|s| s.closed + s.open).sum();
    assert_eq!(closed, result.final_equity - dec!(100_000));
}
