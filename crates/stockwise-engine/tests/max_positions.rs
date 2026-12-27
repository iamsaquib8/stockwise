//! `max_positions`: a rule holds only so many shares, and chooses between those that give a signal on the same
//! day.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::{BTreeMap, BTreeSet};
use stockwise_engine::{
    CostModel, DividendSet, FillModel, FillTiming, ReasonKind, ReplayConfig, ReplayResult,
    TomlStrategySpec, run_replay,
};
use stockwise_types::{Bar, Currency, InstrumentId, MarketEvent, Money, Price, RiskLimits, Side};

const DAY: i64 = 86_400 * 1_000_000_000;
const RISE: &str = "entry = ['close > open']\nexit = ['close < 50']";

fn bar(symbol: &str, day: i64, open: Decimal, close: Decimal) -> MarketEvent {
    let px = |price| Price::try_new(price).unwrap();
    let open_ts_ns = day * DAY + DAY / 2;
    MarketEvent::Bar(Bar {
        instrument: symbol.parse().unwrap(),
        open_ts_ns,
        close_ts_ns: open_ts_ns + DAY / 4,
        open: px(open),
        high: px(open.max(close)),
        low: px(open.min(close)),
        close: px(close),
        volume: dec!(1_000_000),
    })
}

/// Days that open at 100, and close at these prices.
fn closes(symbol: &str, closes: &[i64]) -> Vec<MarketEvent> {
    let days = (0..).zip(closes);
    days.map(|(day, close)| bar(symbol, day, dec!(100), Decimal::from(*close)))
        .collect()
}

fn spec(lines: &str) -> TomlStrategySpec {
    TomlStrategySpec::from_toml(&format!("name = 'r'\nkind = 'rules'\n{lines}")).unwrap()
}

fn test(lines: &str, symbols: &[&str], events: Vec<MarketEvent>) -> (ReplayResult, Vec<String>) {
    test_with(FillModel::Fixed, lines, symbols, events)
}

fn test_with(
    fill_model: FillModel,
    lines: &str,
    symbols: &[&str],
    mut events: Vec<MarketEvent>,
) -> (ReplayResult, Vec<String>) {
    let cfg = ReplayConfig {
        initial_cash: Money::new(dec!(100_000), Currency::USD),
        cost_model: CostModel::none(),
        risk_limits: RiskLimits {
            max_order_notional: dec!(1_000_000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(1_000_000),
            kill_switch_armed: false,
        },
        allow_short: false,
        fill_timing: FillTiming::NextOpen,
        fill_model,
        dividends: DividendSet::default(),
    };
    let symbols: Vec<InstrumentId> = symbols.iter().map(|s| s.parse().unwrap()).collect();
    let mut strategy = spec(lines).with_symbols(&symbols).build().unwrap();
    events.sort_by_key(MarketEvent::ts_ns);
    let result = run_replay(strategy.as_mut(), &events, &cfg).unwrap();
    (result, [strategy.warnings(), strategy.left_out()].concat())
}

/// `(day, side, symbol)` of every fill.
fn fills(result: &ReplayResult) -> Vec<(i64, Side, &str)> {
    let fills = result.fills.iter();
    fills
        .map(|f| (f.ts_ns / DAY, f.side, f.instrument.symbol()))
        .collect()
}

#[test]
fn the_highest_rank_gets_the_free_places() {
    use Side::Buy;
    // All four rise on day 2. The ranks are their gains since the day before.
    let events = || {
        let mut events = closes("AAA", &[100, 100, 101, 100]);
        events.extend(closes("BBB", &[100, 100, 104, 100]));
        events.extend(closes("CCC", &[100, 100, 103, 100]));
        events.extend(closes("DDD", &[100, 100, 102, 100]));
        events
    };
    let rule = format!("order_qty = '1'\n{RISE}\nmax_positions = 2");
    let list = ["DDD", "AAA", "CCC", "BBB"];
    let ranked = format!("{rule}\nrank_by = 'return(1)'");
    let (result, said) = test(&ranked, &list, events());
    assert_eq!(fills(&result), [(3, Buy, "BBB"), (3, Buy, "CCC")]);
    assert_eq!(
        said,
        ["max_positions = 2 left no room for 2 signals: the highest `rank_by` came first"]
    );
    // Without a rank the list decides, whatever the order of the bars.
    for events in [events(), events().into_iter().rev().collect()] {
        let (result, said) = test(&rule, &list, events);
        assert_eq!(fills(&result), [(3, Buy, "DDD"), (3, Buy, "AAA")]);
        assert!(said[0].contains("the first symbols of the list came first"));
    }
    // A rank that is not known yet comes last.
    let late = format!("{rule}\nrank_by = 'return(3)'");
    let mut events = events();
    events.extend([-3, -2, -1].map(|day| bar("AAA", day, dec!(100), dec!(100))));
    let (result, _) = test(&late, &list, events);
    assert_eq!(fills(&result), [(3, Buy, "AAA"), (3, Buy, "DDD")]);
}

#[test]
fn a_sale_makes_room_from_the_next_bar_on() {
    use Side::{Buy, Sell};
    // AAA is bought on day 1 and gives its exit on day 2, when BBB rises for the first time.
    let mut events = closes("AAA", &[101, 100, 40, 100, 100, 100]);
    events.extend(closes("BBB", &[100, 100, 101, 101, 100, 100]));
    let rule = format!("order_qty = '1'\n{RISE}\nmax_positions = 1");
    let (result, said) = test(&rule, &["AAA", "BBB"], events);
    assert_eq!(
        fills(&result),
        [(1, Buy, "AAA"), (3, Sell, "AAA"), (4, Buy, "BBB")]
    );
    assert!(said[0].contains("no room for 1 signal:"), "{said:?}");
}

/// The choice comes after the bars of all shares, and each order still has the reason of its own bar.
#[test]
fn each_order_has_the_reason_of_its_own_bar() {
    use ReasonKind::{Entry, ExitRule, StopLoss};
    // On day 1 all three rise, each by another condition. One of them has no room. On day 3 AAA breaks its stop
    // and BBB its exit, and CCC gets the place that AAA or BBB gives free on day 4.
    let mut events = closes("AAA", &[100, 105, 105, 80, 100, 100]);
    events.extend(closes("BBB", &[100, 205, 205, 98, 100, 100]));
    events.extend(closes("CCC", &[100, 305, 100, 100, 305, 100]));
    let any = "entry = [{ any_of = ['close > 104', 'close > 200', 'close > 300'] }]\n\
               exit = ['close < 99']\nstop_loss_pct = '15'\nmax_positions = 2";
    for size in ["order_qty = '1'", "size = '10%'"] {
        let (result, _) = test(
            &format!("{size}\n{any}"),
            &["AAA", "BBB", "CCC"],
            events.clone(),
        );
        let told: Vec<_> = (result.fills.iter())
            .map(|f| {
                let reason = &result.reasons[&f.client_order_id];
                let day = f.ts_ns / DAY;
                (
                    day,
                    f.instrument.symbol(),
                    reason.kind,
                    reason.text.as_str(),
                )
            })
            .collect();
        assert_eq!(
            told,
            [
                (2, "AAA", Entry, "close > 104"),
                (2, "BBB", Entry, "close > 104 and close > 200"),
                (4, "AAA", StopLoss, "stop loss 15%"),
                (4, "BBB", ExitRule, "close < 99"),
                (
                    5,
                    "CCC",
                    Entry,
                    "close > 104 and close > 200 and close > 300"
                ),
            ],
            "{size}"
        );
    }
}

#[test]
fn an_order_without_shares_keeps_no_place() {
    use Side::Buy;
    // One share of AAA costs more than its part of the account, so nothing is ordered.
    let mut events = Vec::new();
    for (day, rises) in [(0, true), (1, true), (2, false)] {
        let up = Decimal::from(i64::from(rises));
        events.push(bar("AAA", day, dec!(90_000), dec!(90_000) + up));
        events.push(bar(
            "BBB",
            day,
            dec!(100),
            dec!(100) + up * Decimal::from(day),
        ));
    }
    let rule = format!("size = '10%'\n{RISE}\nmax_positions = 1\nrank_by = 'close * -1'");
    let (result, said) = test(&rule, &["AAA", "BBB"], events);
    assert_eq!(fills(&result), [(2, Buy, "BBB")]);
    assert!(said.iter().any(|s| s.contains("too small")), "{said:?}");
}

/// The best share can be too expensive every day, or refused for a risk limit. The next one gets its place.
#[test]
fn a_share_that_cannot_be_bought_blocks_no_other() {
    use Side::Buy;
    let events = || {
        let mut events = Vec::new();
        for day in 0..4 {
            events.push(bar("AAA", day, dec!(90_000), dec!(90_001)));
            events.push(bar("BBB", day, dec!(100), dec!(101)));
        }
        events
    };
    // Ten percent of the account is less than one AAA, and 12 of them are more than the limit for one order.
    for size in ["size = '10%'", "order_qty = '12'"] {
        let rule = format!("{size}\n{RISE}\nmax_positions = 1\nrank_by = 'close'");
        let (result, said) = test(&rule, &["AAA", "BBB"], events());
        assert_eq!(fills(&result), [(1, Buy, "BBB")], "{size}: {said:?}");
        // From the second day on AAA finds no room, because BBB is ordered or held.
        let left_out = said.iter().find(|s| s.contains("no room for")).unwrap();
        assert!(left_out.contains("no room for 3 signals"), "{left_out}");
    }
}

/// Nothing of AAA is traded for two days, so its order waits and keeps its place.
#[test]
fn an_order_that_waits_keeps_its_place() {
    use Side::Buy;
    let mut events = closes("AAA", &[101, 100, 100, 100, 100]);
    for event in &mut events[1..3] {
        if let MarketEvent::Bar(bar) = event {
            bar.volume = Decimal::ZERO;
        }
    }
    events.extend(closes("BBB", &[100, 101, 101, 100, 100]));
    let rule = format!("order_qty = '1'\n{RISE}\nmax_positions = 1");
    let by_volume = FillModel::default();
    let (result, said) = test_with(by_volume, &rule, &["AAA", "BBB"], events);
    assert_eq!(fills(&result), [(3, Buy, "AAA")]);
    assert!(said[0].contains("no room for 2 signals"), "{said:?}");
}

/// Bars of one day belong together, also when those of one share end hours before the others.
#[test]
fn a_share_whose_day_ends_early_is_not_chosen_for_that() {
    use Side::Buy;
    let mut events = closes("AAA", &[100, 101, 100, 100]);
    for event in &mut events {
        if let MarketEvent::Bar(bar) = event {
            bar.close_ts_ns -= DAY / 8;
        }
    }
    events.extend(closes("BBB", &[100, 105, 100, 100]));
    let rule = format!("order_qty = '1'\n{RISE}\nmax_positions = 1\nrank_by = 'return(1)'");
    let (result, _) = test(&rule, &["AAA", "BBB"], events);
    assert_eq!(fills(&result), [(2, Buy, "BBB")]);
}

#[test]
fn nearby_settings_keep_the_new_keys() {
    let spec = spec(
        "size = '20%'\nentry = ['close > sma(6)']\nexit = ['close < sma(12)']\nstop_loss_pct = '4'\n\
         take_profit_pct = '9'\nwait_after_exit = 2\nmax_positions = 3\nrank_by = 'return(5)'",
    );
    let near = spec.parameter_neighbourhood();
    assert!(near.len() > 4, "{}", near.len());
    for one in near {
        let label = one.params_label();
        assert!(
            label.ends_with(
                "stop_loss_pct=4 take_profit_pct=9 wait_after_exit=2 max_positions=3 rank_by=return(5)"
            ),
            "{label}"
        );
    }
}

/// Prices that go up and down without a pattern, for ten shares.
fn random_walks(symbols: &[&str]) -> Vec<MarketEvent> {
    let mut seed = 7_u64;
    let mut next = |span: i64| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (seed >> 33) as i64 % (2 * span + 1) - span
    };
    let mut events = Vec::new();
    for symbol in symbols {
        let mut last = 1_000;
        for day in 0..300 {
            // Now and then a share does not trade.
            if next(20) == 0 {
                continue;
            }
            let open = last + next(10);
            last = (open + next(30)).max(500);
            events.push(bar(symbol, day, open.into(), last.into()));
        }
    }
    events
}

#[test]
fn never_more_than_so_many_are_held_and_enough_room_changes_nothing() {
    let symbols = ["AA", "BB", "CC", "DD", "EE", "FF", "GG", "HH", "II", "JJ"];
    let rule = "order_qty = '3'\nentry = ['close > sma(5)']\nexit = ['close < sma(8)']\n\
                stop_loss_pct = '4'\nwait_after_exit = 2";
    let (free, _) = test(rule, &symbols, random_walks(&symbols));
    assert!(free.fills.len() > 200, "{}", free.fills.len());
    let most = |result: &ReplayResult| {
        let mut held: BTreeMap<&str, Decimal> = BTreeMap::new();
        let mut most = 0;
        for fill in &result.fills {
            *held.entry(fill.instrument.symbol()).or_default() +=
                fill.side.sign() * fill.fill_qty.as_decimal();
            held.retain(|_, qty| !qty.is_zero());
            most = most.max(held.len());
        }
        most
    };
    assert!(most(&free) > 6);
    for (max, rank) in [(1, ""), (3, ""), (3, "\nrank_by = 'return(5)'")] {
        let limited = format!("{rule}\nmax_positions = {max}{rank}");
        let (result, said) = test(&limited, &symbols, random_walks(&symbols));
        assert_eq!(most(&result), max, "{limited}");
        assert!(said.iter().any(|s| s.contains("left no room for")));
    }
    let (result, said) = test(
        &format!("{rule}\nmax_positions = 10"),
        &symbols,
        random_walks(&symbols),
    );
    let of = |r: &ReplayResult| -> BTreeSet<String> {
        let fills = r.fills.iter();
        fills
            .map(|f| format!("{} {} {} {}", f.ts_ns, f.instrument, f.side, f.fill_price))
            .collect()
    };
    assert_eq!(of(&result), of(&free));
    assert_eq!(result.final_equity, free.final_equity);
    assert!(
        said.iter().all(|s| !s.contains("max_positions")),
        "{said:?}"
    );
}

#[test]
fn the_file_is_checked() {
    let rule = |lines: &str| spec(&format!("order_qty = '1'\n{RISE}\n{lines}"));
    let good = rule("max_positions = 3\nrank_by = 'return(126)'");
    assert_eq!(
        good.params_label(),
        "no windows max_positions=3 rank_by=return(126)"
    );
    assert_eq!(good.warmup_bars(), 127);
    // A signal is about one share, so this changes neither the record of the rule nor its hash.
    assert_eq!(good.signal_settings(), rule("").signal_settings());
    assert!(good.build().is_ok());
    let other = rule("max_positions = 3\nrank_by = 'close / close of ^GSPC'");
    let looks_at = other.reference_symbols().unwrap();
    assert_eq!(looks_at, ["^GSPC".parse().unwrap()]);
    for (lines, why) in [
        ("max_positions = 0", "1 or more"),
        ("rank_by = 'return(126)'", "or max_positions"),
        ("max_positions = 3\nrank_by = 'returns(126)'", "rank_by"),
    ] {
        let err = rule(lines).build().err().expect(lines).to_string();
        assert!(err.contains(why), "{lines}: {err}");
    }
    let basket = "name = 'b'\nkind = 'rebalance'\nevery = 'month'\nmax_positions = 3";
    let ids: Vec<InstrumentId> = ["AAPL", "MSFT"].map(|s| s.parse().unwrap()).to_vec();
    let basket = TomlStrategySpec::from_toml(basket)
        .unwrap()
        .with_symbols(&ids);
    let err = basket.build().err().unwrap().to_string();
    assert!(err.contains("`max_positions` can't be used"), "{err}");
}

/// Bought at one close and sold at the next: the place has to be free again.
#[test]
fn a_place_is_free_again_when_the_shares_were_held_for_one_bar() {
    use Side::{Buy, Sell};
    for (timing, days) in [
        (FillTiming::NextOpen, [1, 2, 4]),
        (FillTiming::SameClose, [0, 1, 3]),
    ] {
        let mut events = closes("AAA", &[101, 40, 40, 40, 40, 40]);
        events.extend(closes("BBB", &[100, 100, 100, 101, 100, 100]));
        events.sort_by_key(MarketEvent::ts_ns);
        let cfg = ReplayConfig {
            initial_cash: Money::new(dec!(100_000), Currency::USD),
            cost_model: CostModel::none(),
            risk_limits: RiskLimits {
                max_order_notional: dec!(1_000_000),
                max_position_weight_pct: dec!(100),
                max_daily_loss: dec!(1_000_000),
                kill_switch_armed: false,
            },
            allow_short: false,
            fill_timing: timing,
            fill_model: FillModel::Fixed,
            dividends: DividendSet::default(),
        };
        let ids: Vec<InstrumentId> = ["AAA", "BBB"].iter().map(|s| s.parse().unwrap()).collect();
        let rule = format!("order_qty = '1'\n{RISE}\nmax_positions = 1");
        let mut strategy = spec(&rule).with_symbols(&ids).build().unwrap();
        let result = run_replay(strategy.as_mut(), &events, &cfg).unwrap();
        let [bought, sold, next] = days;
        assert_eq!(
            fills(&result),
            [
                (bought, Buy, "AAA"),
                (sold, Sell, "AAA"),
                (next, Buy, "BBB")
            ],
            "{timing:?}"
        );
    }
}
