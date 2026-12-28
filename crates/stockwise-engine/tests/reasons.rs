//! Why positions were closed in a backtest, and how far they had gone before.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use stockwise_engine::breakdown::Sale;
use stockwise_engine::{
    Breakdown, CostModel, FillModel, FillTiming, LastDay, ReasonKind, ReplayConfig, ReplayResult,
    breakdown, parse_toml_strategy, run_replay,
};
use stockwise_types::{Bar, Currency, InstrumentId, MarketEvent, Money, Price, RiskLimits};

const DAY_NS: i64 = 86_400 * 1_000_000_000;

/// Daily bars that open at the close before.
fn bars(symbol: &str, closes: &[i64]) -> Vec<MarketEvent> {
    let px = |v: i64| Price::try_new(v.into()).unwrap();
    let mut open = closes[0];
    (0..)
        .zip(closes)
        .map(|(n, close)| {
            let bar = Bar {
                instrument: symbol.parse().unwrap(),
                open_ts_ns: n * DAY_NS,
                close_ts_ns: n * DAY_NS + DAY_NS / 4,
                open: px(open),
                high: px(open.max(*close)),
                low: px(open.min(*close)),
                close: px(*close),
                volume: dec!(1000000),
            };
            open = *close;
            MarketEvent::Bar(bar)
        })
        .collect()
}

fn test(rules: &str, events: &[MarketEvent], fill_timing: FillTiming) -> (ReplayResult, Breakdown) {
    let currency = events[0].instrument().infer_currency(Currency::USD);
    let config = ReplayConfig {
        initial_cash: Money::new(dec!(100000), currency),
        cost_model: CostModel::none(),
        risk_limits: RiskLimits {
            max_order_notional: dec!(100000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(100000),
            kill_switch_armed: false,
        },
        allow_short: false,
        fill_timing,
        fill_model: FillModel::Fixed,
        dividends: Default::default(),
    };
    let text = format!("name = \"t\"\nkind = \"rules\"\norder_qty = \"10\"\n{rules}");
    let mut strategy = parse_toml_strategy(&text).unwrap();
    let result = run_replay(strategy.as_mut(), events, &config).unwrap();
    let ids: Vec<InstrumentId> = vec![events[0].instrument().clone()];
    let parts = breakdown(&result, &ids, events).unwrap();
    agrees(&result, &parts);
    (result, parts)
}

/// The parts add up to the statistics of the test.
fn agrees(result: &ReplayResult, parts: &Breakdown) {
    assert_eq!(parts.sales.len(), result.trades);
    let gains: usize = parts.reasons.iter().map(|r| r.with_gain).sum();
    assert_eq!(gains, result.winning_trades);
    let closed: Decimal = parts.reasons.iter().map(|r| r.result).sum();
    let open: Decimal = parts.shares.iter().map(|s| s.open).sum();
    assert_eq!(
        closed + open,
        result.final_equity - result.initial_cash.amount
    );
}

fn why(sale: &Sale) -> (ReasonKind, &str) {
    let reason = sale.reason.as_ref().unwrap();
    (reason.kind, reason.text.as_str())
}

#[test]
fn each_way_to_sell_is_named() {
    let closes = [100, 101, 110, 120, 118, 100, 90, 95, 96, 97, 98];
    for (rules, kind, text) in [
        (
            "entry = [\"close > 100\"]\nexit = [\"close < 105\"]",
            ReasonKind::ExitRule,
            "close < 105",
        ),
        (
            "entry = [\"close > 100\"]\nexit = [\"close < 1\"]\ntrailing_stop_pct = \"10\"",
            ReasonKind::TrailingStop,
            "trailing stop 10%",
        ),
        (
            "entry = [\"close > 100\"]\nexit = [\"close < 1\"]\natr_stop_mult = 1.0\natr_period = 2",
            ReasonKind::AtrStop,
            "stop at 1 ATR(2)",
        ),
        (
            "entry = [\"close > 100\"]\nexit = [\"close < 1\"]\nexit_after_bars = 2",
            ReasonKind::Bars,
            "held for 2 bars",
        ),
        (
            "entry = [\"close > 100\"]\nexit = [\"close < 1\"]\nstop_loss_pct = \"10\"",
            ReasonKind::StopLoss,
            "stop loss 10%",
        ),
        (
            "entry = [\"close > 100\"]\nexit = [\"close < 1\"]\ntake_profit_pct = \"15.0\"",
            ReasonKind::TakeProfit,
            "take profit 15%",
        ),
    ] {
        let (result, parts) = test(rules, &bars("AAPL", &closes), FillTiming::NextOpen);
        assert_eq!(why(&parts.sales[0]), (kind, text), "{rules}");
        assert_eq!(parts.reasons[0].kind, Some(kind), "{rules}");
        // The buys have theirs as well.
        let buy = &result.reasons[&result.fills[0].client_order_id];
        assert_eq!(
            (buy.kind, buy.text.as_str()),
            (ReasonKind::Entry, "close > 100")
        );
    }
}

#[test]
fn a_stop_is_named_when_the_exit_rule_holds_as_well() {
    let rules = "entry = [\"close > 100\"]\nexit = [\"close < 105\"]\ntrailing_stop_pct = \"5\"";
    let closes = [100, 101, 110, 120, 90, 91];
    let (_, parts) = test(rules, &bars("AAPL", &closes), FillTiming::NextOpen);
    assert_eq!(why(&parts.sales[0]).0, ReasonKind::TrailingStop);
}

#[test]
fn of_several_exits_on_one_bar_the_fixed_stop_comes_first_and_the_target_after_the_stops() {
    // Bought at 101. Each list ends with the bar that sells and the one after it.
    let all = "entry = [\"close > 100\"]\nexit = [\"close < 100\"]\nstop_loss_pct = \"10\"\n\
               take_profit_pct = \"15\"\ntrailing_stop_pct = \"5\"";
    let bars_too = format!("{all}\nexit_after_bars = 2");
    for (rules, closes, kind) in [
        // Below both stops, with the exit rule.
        (all, vec![100, 101, 110, 90, 90], ReasonKind::StopLoss),
        // Below the one that follows the price.
        (all, vec![100, 101, 104, 98, 98], ReasonKind::TrailingStop),
        // Above the target, where no stop is.
        (all, vec![100, 101, 110, 120, 120], ReasonKind::TakeProfit),
        (
            &bars_too,
            vec![100, 101, 110, 120, 120],
            ReasonKind::TakeProfit,
        ),
        (&bars_too, vec![100, 101, 110, 111, 111], ReasonKind::Bars),
    ] {
        let (_, parts) = test(rules, &bars("AAPL", &closes), FillTiming::NextOpen);
        assert_eq!(why(&parts.sales[0]).0, kind, "{closes:?}");
    }
}

#[test]
fn of_conditions_of_which_one_is_enough_those_that_hold_are_named() {
    let rules =
        "entry = [\"close > 100\"]\nexit = [{ any_of = [\"close > 115\", \"close < 50\"] }]";
    let closes = [100, 101, 110, 120, 118];
    let (_, parts) = test(rules, &bars("AAPL", &closes), FillTiming::NextOpen);
    assert_eq!(why(&parts.sales[0]), (ReasonKind::ExitRule, "close > 115"));
}

#[test]
fn a_sale_says_how_far_its_position_had_gone() {
    // Bought at the open of the third bar for 101, and sold at the open after the close of 80.
    let rules = "entry = [\"close > 100\"]\nexit = [\"close < 85\"]";
    let closes = [100, 101, 98, 120, 90, 80, 200, 300];
    let (result, parts) = test(rules, &bars("AAPL", &closes), FillTiming::NextOpen);
    let sale = &parts.sales[0];
    assert_eq!(result.fills[0].fill_price.as_decimal(), dec!(101));
    assert_eq!(result.fills[1].fill_price.as_decimal(), dec!(80));
    // 120 and 80 against 101. The 200 came after the sale.
    assert_eq!((sale.best_pct, sale.worst_pct), (dec!(18.81), dec!(-20.79)));
    assert_eq!(sale.result, dec!(-210));

    // At the close of the signal: bought for 101 at the close of the second bar, sold at that of 80.
    let (result, parts) = test(rules, &bars("AAPL", &closes), FillTiming::SameClose);
    assert_eq!(result.fills[1].fill_price.as_decimal(), dec!(80));
    let sale = &parts.sales[0];
    assert_eq!((sale.best_pct, sale.worst_pct), (dec!(18.81), dec!(-20.79)));
}

#[test]
fn a_new_position_begins_its_way_again_and_an_open_one_is_no_sale() {
    let rules = "entry = [\"close > 100\"]\nexit = [\"close < 100\"]";
    let closes = [100, 101, 150, 99, 99, 101, 102, 99, 99, 101, 110];
    let (result, parts) = test(rules, &bars("AAPL", &closes), FillTiming::NextOpen);
    let ways: Vec<_> = (parts.sales.iter())
        .map(|s| (s.best_pct, s.worst_pct))
        .collect();
    // 150 and 99 against 101, then 102 and 99.
    assert_eq!(
        ways,
        [(dec!(48.51), dec!(-1.98)), (dec!(0.99), dec!(-1.98))]
    );
    assert_eq!(result.fills.len(), 5);
    assert_eq!(parts.shares[0].open_qty, dec!(10));
}

#[test]
fn an_order_that_took_several_bars_is_one_sale() {
    let rules = "entry = [\"close > 100\"]\nexit = [\"close < 100\"]";
    let mut events = bars("AAPL", &[100, 101, 102, 99, 98, 97, 96, 95]);
    // The volume lets only a part of the sale through on each bar.
    for event in &mut events[4..] {
        if let MarketEvent::Bar(bar) = event {
            bar.volume = dec!(40);
        }
    }
    let config = ReplayConfig {
        initial_cash: Money::new(dec!(100000), Currency::USD),
        cost_model: CostModel::none(),
        risk_limits: RiskLimits {
            max_order_notional: dec!(100000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(100000),
            kill_switch_armed: false,
        },
        allow_short: false,
        fill_timing: FillTiming::NextOpen,
        fill_model: FillModel::default(),
        dividends: Default::default(),
    };
    let text = format!("name = \"t\"\nkind = \"rules\"\norder_qty = \"10\"\n{rules}");
    let mut strategy = parse_toml_strategy(&text).unwrap();
    let result = run_replay(strategy.as_mut(), &events, &config).unwrap();
    let parts = breakdown(&result, &[events[0].instrument().clone()], &events).unwrap();
    agrees(&result, &parts);
    let sold = result.fills.len() - 1;
    assert!(sold > 1, "{:?}", result.fills);
    let sale = &parts.sales[0];
    assert!(sale.qty > result.fills[1].fill_qty.as_decimal());
}

/// Every wrapper has to pass the reasons of the strategy inside on. One that forgets it loses them here.
#[test]
fn every_fill_has_a_reason_through_all_wrappers() {
    let closes: Vec<i64> = (0..300)
        .map(|n| 100 + (n * 7) % 40 - (n * 3) % 17)
        .collect();
    let events = bars("AAPL", &closes);
    for strategy in [
        "kind = \"rules\"\nentry = [\"close > sma(5)\"]\nexit = [\"close < sma(5)\"]",
        "kind = \"sma_cross\"\nfast = 2\nslow = 5",
        "kind = \"rsi_reversion\"\nperiod = 3\noversold = 40\noverbought = 60",
        "kind = \"breakout\"\nlookback = 4",
    ] {
        let text = format!(
            "name = \"t\"\n{strategy}\nsize = \"25%\"\ntrailing_stop_pct = \"6\"\natr_stop_mult = 1.5\n\
             atr_period = 3\nexit_after_bars = 6\nstop_loss_pct = \"5\"\ntake_profit_pct = \"8\"\n\
             wait_after_exit = 1\nmax_positions = 1"
        );
        let config = ReplayConfig {
            initial_cash: Money::new(dec!(100000), Currency::USD),
            cost_model: CostModel::none(),
            risk_limits: RiskLimits {
                max_order_notional: dec!(100000),
                max_position_weight_pct: dec!(100),
                max_daily_loss: dec!(100000),
                kill_switch_armed: false,
            },
            allow_short: false,
            fill_timing: FillTiming::NextOpen,
            fill_model: FillModel::Fixed,
            dividends: Default::default(),
        };
        // `signal check` wraps it once more.
        let mut wrapped = LastDay::new(parse_toml_strategy(&text).unwrap());
        let result = run_replay(&mut wrapped, &events, &config).unwrap();
        assert!(
            result.fills.len() > 10,
            "{strategy}: {}",
            result.fills.len()
        );
        for fill in &result.fills {
            let reason = result.reasons.get(&fill.client_order_id);
            assert!(reason.is_some(), "{strategy}: {fill:?}");
        }
    }
}

/// In Sydney a session opens on the evening before in UTC.
#[test]
fn the_first_session_of_a_month_in_sydney_counts_in_that_month() {
    let utc = |time: &str| {
        let time = chrono::DateTime::parse_from_rfc3339(time).unwrap();
        time.timestamp_nanos_opt().unwrap()
    };
    // Sessions of 29, 30 and 31 December 2026 and 1 February 2027, which is a Monday, and of the day after.
    let mut events = bars("BHP.AX", &[100, 100, 100, 150, 150]);
    let opens = [
        "2026-12-28T23:00:00Z",
        "2026-12-29T23:00:00Z",
        "2026-12-30T23:00:00Z",
        "2027-01-31T23:00:00Z",
        "2027-02-01T23:00:00Z",
    ];
    for (event, open) in events.iter_mut().zip(opens) {
        if let MarketEvent::Bar(bar) = event {
            bar.open_ts_ns = utc(open);
            bar.close_ts_ns = bar.open_ts_ns + 6 * 3_600_000_000_000 - 1;
        }
    }
    let rules = "entry = [\"close > 1\"]\nexit = [\"close < 1\"]";
    let (_, parts) = test(rules, &events, FillTiming::NextOpen);
    let months: Vec<_> = (parts.years.iter())
        .flat_map(|y| y.months.iter().map(|m| (y.year, m.month, m.return_pct)))
        .collect();
    // Ten shares that rose by 50, on 100,000. In UTC all of it would lie in January.
    assert_eq!(months, [(2026, 12, 0.0), (2027, 2, 0.5)]);
    assert!(!parts.years[1].months[0].whole);
    assert!(parts.falls.is_empty());
}
