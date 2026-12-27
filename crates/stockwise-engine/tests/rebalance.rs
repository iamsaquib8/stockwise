//! Baskets held at target weights: timing, quantities, cash, and the same trades in paper trading.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use stockwise_bus::SimulatedClock;
use stockwise_engine::{
    CostModel, FillModel, FillTiming, PaperBackplane, PaperBroker, ReplayConfig, ReplayResult,
    TomlStrategySpec, resolve_strategy_spec, run_cpcv, run_replay, step,
};
use stockwise_types::{
    Bar, Currency, Fill, InstrumentId, MarketEvent, Money, Price, Qty, RiskLimits, Side,
};

use Side::{Buy, Sell};

const DAY_NS: i64 = 86_400 * 1_000_000_000;

// Trading days of 2025, counted from 1970-01-01.
const JAN_30: i64 = 20_118;
const JAN_31: i64 = 20_119;
const FEB_3: i64 = 20_122;
const FEB_4: i64 = 20_123;
const FEB_5: i64 = 20_124;
const FEB_6: i64 = 20_125;

fn id(symbol: &str) -> InstrumentId {
    symbol.parse().unwrap()
}

/// A daily bar as Yahoo sends it: from 14:30 UTC until just before 14:30 the next day.
fn bar(symbol: &str, day: i64, open: Decimal, close: Decimal) -> MarketEvent {
    let px = |v| Price::try_new(v).unwrap();
    let open_ts_ns = day * DAY_NS + DAY_NS * 29 / 48;
    MarketEvent::Bar(Bar {
        instrument: id(symbol),
        open_ts_ns,
        close_ts_ns: open_ts_ns + DAY_NS - 1,
        open: px(open),
        high: px(open.max(close)),
        low: px(open.min(close)),
        close: px(close),
        volume: dec!(1000),
    })
}

/// One bar per symbol and day that opens and closes at the given price; 0 means no bar.
fn table(symbols: &[&str], rows: &[(i64, &[i64])]) -> Vec<MarketEvent> {
    let mut out = Vec::new();
    for (day, prices) in rows {
        for (symbol, price) in symbols.iter().zip(*prices).filter(|(_, p)| **p > 0) {
            out.push(bar(
                symbol,
                *day,
                Decimal::from(*price),
                Decimal::from(*price),
            ));
        }
    }
    out
}

fn limits(weight: Decimal) -> RiskLimits {
    RiskLimits {
        max_order_notional: dec!(10_000_000),
        max_position_weight_pct: weight,
        max_daily_loss: dec!(10_000_000),
        kill_switch_armed: false,
    }
}

fn cfg(cash: Decimal, cost_model: CostModel) -> ReplayConfig {
    ReplayConfig {
        initial_cash: Money::new(cash, Currency::USD),
        cost_model,
        risk_limits: limits(dec!(100)),
        allow_short: false,
        fill_timing: FillTiming::NextOpen,
        fill_model: FillModel::Fixed,
        dividends: Default::default(),
    }
}

fn spec(symbols: &[&str], body: &str) -> TomlStrategySpec {
    let ids: Vec<InstrumentId> = symbols.iter().map(|s| id(s)).collect();
    toml::from_str::<TomlStrategySpec>(&format!("name = 'b'\nkind = 'rebalance'\n{body}"))
        .unwrap()
        .with_symbols(&ids)
}

fn run(spec: &TomlStrategySpec, events: &[MarketEvent], cfg: &ReplayConfig) -> ReplayResult {
    let mut strategy = spec.clone().build().unwrap();
    let result = run_replay(strategy.as_mut(), events, cfg).unwrap();
    assert_eq!(
        result.reject_reasons.len(),
        0,
        "{:?}",
        result.reject_reasons
    );
    result
}

fn fills(result: &ReplayResult) -> Vec<(&str, i64, Side, Decimal)> {
    let row = |f: &Fill| (f.ts_ns / DAY_NS, f.side, f.fill_qty.as_decimal());
    let rows = result.fills.iter().map(|f| (f.instrument.symbol(), row(f)));
    rows.map(|(s, (day, side, qty))| (s, day, side, qty))
        .collect()
}

/// Cash after each fill.
fn cash_path(start: Decimal, fills: &[Fill]) -> Vec<Decimal> {
    let mut cash = start;
    let mut out = Vec::new();
    for f in fills {
        cash -= f.side.sign() * f.notional(Decimal::ONE).unwrap() + f.fee.amount;
        out.push(cash);
    }
    out
}

#[test]
fn two_rebalances_match_the_numbers_worked_out_by_hand() {
    let events = table(
        &["AAA", "BBB"],
        &[
            (JAN_30, &[100, 50]),
            (JAN_31, &[100, 50]),
            (FEB_3, &[120, 40]),
            (FEB_4, &[120, 41]),
            (FEB_5, &[120, 41]),
            (FEB_6, &[150, 41]),
        ],
    );
    let spec = spec(
        &["AAA", "BBB"],
        "every = 'month'\n[weights]\nAAA = '50%'\nBBB = '30%'",
    );
    // 0.1% slippage and 0.1% fees.
    let result = run(
        &spec,
        &events,
        &cfg(dec!(10000), CostModel::crypto_bps(dec!(10))),
    );
    assert_eq!(
        fills(&result),
        [
            // 30 January: 50% and 30% of 10,000 at 100 and 50.
            ("AAA", JAN_31, Buy, dec!(50)),
            ("BBB", JAN_31, Buy, dec!(60)),
            // 3 February: equity 1,983.99 + 6,000 + 2,400 = 10,383.99, so 43 AAA are wanted.
            ("AAA", FEB_4, Sell, dec!(7)),
            // 4 February: equity 2,822.31 + 5,160 + 2,460 = 10,442.31, so 76 BBB are wanted.
            ("BBB", FEB_5, Buy, dec!(16)),
        ]
    );
    assert_eq!(
        cash_path(dec!(10000), &result.fills),
        // 5,005 and 3,003, then 839.16, then 656.656, each with 0.1% in fees, to the cent.
        [dec!(4989.99), dec!(1983.99), dec!(2822.31), dec!(2164.994)]
    );
    assert_eq!(
        result.final_equity,
        dec!(2164.994) + dec!(6450) + dec!(3116)
    );
}

#[test]
fn drift_restores_the_weights_only_beyond_the_limit() {
    let events = table(
        &["AAA", "BBB"],
        &[
            (JAN_30, &[100, 100]),
            // 52.4% is within 10 points of 50%.
            (JAN_31, &[110, 100]),
            // 8,000 of 13,000 is 61.5%.
            (FEB_3, &[160, 100]),
            (FEB_4, &[160, 100]),
            (FEB_5, &[160, 100]),
        ],
    );
    let spec = spec(
        &["AAA", "BBB"],
        "drift = '10%'\nweights = { AAA = '50%', BBB = '40%' }",
    );
    // Bought at the open of 31 January, 110 for AAA, so 500 less cash than at 100.
    let result = run(&spec, &events, &cfg(dec!(10500), CostModel::none()));
    assert_eq!(
        fills(&result),
        [
            ("AAA", JAN_31, Buy, dec!(52)),
            ("BBB", JAN_31, Buy, dec!(42)),
            // Equity 580 + 8,320 + 4,200 = 13,100: 40 AAA and 52 BBB are wanted.
            ("AAA", FEB_4, Sell, dec!(12)),
            ("BBB", FEB_5, Buy, dec!(10)),
        ]
    );
}

#[test]
fn a_share_too_dear_for_its_weight_does_not_trigger_the_drift_rule() {
    let dear = 9_000;
    let events = table(
        &["AAA", "BBB"],
        &[
            (JAN_30, &[100, dear]),
            (JAN_31, &[100, dear]),
            (FEB_3, &[104, dear]),
            (FEB_4, &[104, dear]),
            (FEB_5, &[104, dear]),
        ],
    );
    let spec = spec(
        &["AAA", "BBB"],
        "drift = '10%'\nweights = { AAA = '50%', BBB = '40%' }",
    );
    let mut strategy = spec.clone().build().unwrap();
    let cfg = cfg(dec!(10000), CostModel::none());
    let result = run_replay(strategy.as_mut(), &events, &cfg).unwrap();
    assert_eq!(fills(&result), [("AAA", JAN_31, Buy, dec!(50))]);
    let warnings = strategy.warnings();
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0].contains("not enough for one share"),
        "{warnings:?}"
    );
}

/// The same events with the symbols of each day in the opposite order.
fn reversed_within_days(events: &[MarketEvent]) -> Vec<MarketEvent> {
    let days = events.chunk_by(|a, b| a.ts_ns() == b.ts_ns());
    days.flat_map(|day| day.iter().rev().cloned()).collect()
}

fn assert_order_does_not_matter(spec: &TomlStrategySpec, events: &[MarketEvent], cash: Decimal) {
    let cfg = cfg(cash, CostModel::us_zero());
    let sorted = |events: &[MarketEvent]| {
        let result = run(spec, events, &cfg);
        let mut fills = result.fills;
        fills.sort_by(|a, b| a.client_order_id.cmp(&b.client_order_id));
        fills.iter_mut().for_each(|f| f.venue_order_id.clear());
        (fills, result.final_equity)
    };
    assert_eq!(sorted(events), sorted(&reversed_within_days(events)));
}

#[test]
fn missing_days_and_late_listings_wait_without_guessing() {
    let symbols = ["AAA", "BBB", "CCC"];
    let events = table(
        &symbols,
        &[
            // CCC is not listed yet, so nothing is decided until the day after.
            (JAN_30, &[100, 100, 0]),
            (JAN_31, &[100, 100, 0]),
            // BBB has no bar: its order waits, and so does the rebalance of February.
            (FEB_3, &[100, 0, 100]),
            (FEB_4, &[100, 100, 100]),
            (FEB_5, &[100, 100, 100]),
        ],
    );
    let spec = spec(&symbols, "every = 'month'");
    let result = run(&spec, &events, &cfg(dec!(10000), CostModel::none()));
    assert_eq!(
        fills(&result),
        [
            ("AAA", FEB_3, Buy, dec!(33)),
            ("BBB", FEB_4, Buy, dec!(33)),
            // 33 would cost 3,300, but 95% of the 3,400 in cash is 3,230.
            ("CCC", FEB_5, Buy, dec!(32)),
        ]
    );
    assert_order_does_not_matter(&spec, &events, dec!(10000));
}

#[test]
fn a_symbol_that_stopped_trading_does_not_hold_up_the_others() {
    let events = table(
        &["AAA", "BBB"],
        &[
            (JAN_30, &[100, 100]),
            (JAN_31, &[100, 100]),
            (FEB_3, &[100, 0]),
            // Ten days after its last bar, BBB is no longer waited for.
            (JAN_31 + 10, &[50, 0]),
            (JAN_31 + 11, &[50, 0]),
        ],
    );
    let spec = spec(&["AAA", "BBB"], "every = 'month'\nmin_trade = '1%'");
    let result = run(&spec, &events, &cfg(dec!(10000), CostModel::none()));
    // Both buys are cut to 95% of the cash. Equity is then 600 + 2,350 + 4,700 = 7,650, of which
    // half is 76 AAA; the cash allows 11 of the 29 that are missing.
    assert_eq!(
        fills(&result),
        [
            ("AAA", JAN_31, Buy, dec!(47)),
            ("BBB", JAN_31, Buy, dec!(47)),
            ("AAA", JAN_31 + 11, Buy, dec!(11)),
        ]
    );
}

#[test]
fn the_strongest_symbols_that_pass_the_filter_are_held() {
    let symbols = ["AAA", "BBB", "CCC"];
    let body = "every = 'month'\ntop = 1\nrank_by = 'return(1)'\nhold_if = ['close > 90']";
    let bought = |last: &[i64]| {
        let events = table(
            &symbols,
            &[
                (JAN_30, &[100, 100, 40]),
                (JAN_31, &[100, 100, 40]),
                (FEB_3, last),
                (FEB_4, last),
            ],
        );
        let result = run(
            &spec(&symbols, body),
            &events,
            &cfg(dec!(10000), CostModel::none()),
        );
        let names = result
            .fills
            .iter()
            .map(|f| f.instrument.symbol().to_string());
        names.collect::<Vec<_>>()
    };
    // CCC rose most, but closes below 90.
    assert_eq!(bought(&[110, 120, 80]), ["BBB"]);
    // A tie goes to the first symbol in the alphabet.
    assert_eq!(bought(&[120, 120, 80]), ["AAA"]);
    assert!(bought(&[80, 85, 80]).is_empty());
}

#[test]
fn a_basket_holds_shares_only_while_another_symbol_allows_it() {
    let symbols = ["AAA", "BBB"];
    let days: Vec<(i64, &[i64])> = [JAN_30, JAN_31, FEB_3, FEB_4, FEB_5, FEB_6]
        .iter()
        .map(|day| (*day, &[100, 100][..]))
        .collect();
    let events = table(&symbols, &days);
    let index = |closes: [i64; 6]| -> Vec<Bar> {
        let bars = days.iter().zip(closes).map(|((day, _), close)| {
            let MarketEvent::Bar(bar) =
                bar("^GSPC", *day, Decimal::from(close), Decimal::from(close))
            else {
                unreachable!()
            };
            bar
        });
        bars.collect()
    };
    let body = "every = 'month'\nhold_if = ['close of ^GSPC > 50']\n\
                weights = { AAA = '40%', BBB = '40%' }";
    let traded = |closes| {
        let spec = spec(&symbols, body).with_references(index(closes));
        let result = run(&spec, &events, &cfg(dec!(10000), CostModel::none()));
        let days = result.fills.iter().map(|f| (f.ts_ns / DAY_NS, f.side));
        days.collect::<Vec<_>>()
    };
    // The first finished days of the two months are 30 January and 3 February.
    let bought = [(JAN_31, Buy), (JAN_31, Buy)];
    assert_eq!(traded([60, 10, 60, 10, 10, 10]), bought);
    assert_eq!(
        traded([60, 60, 10, 60, 60, 60]),
        [bought[0], bought[1], (FEB_4, Sell), (FEB_4, Sell)]
    );
    assert_eq!(traded([10; 6]), []);
    let alone = "every = 'month'\ntop = 1\nrank_by = 'close of ^GSPC'";
    let error = spec(&symbols, alone).with_references(index([1; 6])).build();
    let error = error.err().unwrap().to_string();
    assert!(error.contains("the same for every symbol"), "{error}");
}

/// Five symbols on random walks, with holes and one late listing.
fn market(days: i64) -> Vec<MarketEvent> {
    let mut seed = 7_u64;
    let mut next = |span: i64| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (seed >> 33) as i64 % (2 * span + 1) - span
    };
    let mut last = [10_000_i64, 4_000, 25_000, 8_000, 15_000];
    let mut out = Vec::new();
    for day in (JAN_30..JAN_30 + days).filter(|d| (d - 4).rem_euclid(7) < 5) {
        for (symbol, price) in SYMBOLS.iter().zip(&mut last) {
            let open = *price * (1_000 + next(10)) / 1_000;
            *price = open * (1_000 + next(30)) / 1_000;
            let missing = next(100) > 97 || (*symbol == "EEE" && day < JAN_30 + 100);
            if !missing {
                out.push(bar(
                    symbol,
                    day,
                    Decimal::new(open, 2),
                    Decimal::new(*price, 2),
                ));
            }
        }
    }
    out
}

const SYMBOLS: [&str; 5] = ["AAA", "BBB", "CCC", "DDD", "EEE"];

const BASKETS: [&str; 3] = [
    "every = 'week'\ndrift = '2%'",
    "every = 'month'\ntop = 2\nrank_by = 'return(20)'\nhold_if = ['close > sma(30)']",
    "every = 'month'\nweights = { AAA = '40%', BBB = '30%', CCC = '20%', DDD = '5%', EEE = '5%' }",
];

#[test]
fn baskets_never_overdraw_and_trade_the_same_in_paper_and_in_any_symbol_order() {
    let events = market(700);
    for body in BASKETS {
        let spec = spec(&SYMBOLS, body);
        let cost_model = CostModel::for_instrument(&id("AAA"));
        let replayed = run(&spec, &events, &cfg(dec!(100000), cost_model));
        assert!(replayed.fills.len() > 20, "{body}");
        let cash = cash_path(dec!(100000), &replayed.fills);
        assert!(cash.iter().all(|c| *c >= Decimal::ZERO), "{body}");
        assert_order_does_not_matter(&spec, &events, dec!(100000));

        let (mut paper, paper_cash) = paper(&spec, &events, dec!(100000));
        let mut expected = replayed.fills;
        for fill in paper.iter_mut().chain(&mut expected) {
            fill.venue_order_id.clear();
        }
        assert_eq!(paper, expected, "{body}");
        assert_eq!(paper_cash, cash[cash.len() - 1]);
    }
}

#[test]
fn cross_validation_tries_other_periods_and_windows() {
    let events = market(700);
    let cfg = cfg(dec!(100000), CostModel::us_zero());
    let labels = |body: &str| -> Vec<String> {
        let report = run_cpcv(&spec(&SYMBOLS, body), &[], &events, &cfg).unwrap();
        report.trials.into_iter().map(|t| t.params).collect()
    };
    assert_eq!(
        labels("every = 'quarter'\ndrift = '4%'"),
        [
            "every=quarter drift=4%",
            "every=week drift=4%",
            "every=month drift=4%",
            "every=year drift=4%",
            "every=quarter drift=2%",
            "every=quarter drift=6%",
        ]
    );
    let ranked = labels(BASKETS[1]);
    assert_eq!(ranked[0], "every=month top=2 sma(30) return(20)");
    assert!(ranked.contains(&"every=month top=2 sma(30) return(10)".to_string()));
    assert!(ranked.contains(&"every=month top=2 sma(45) return(30)".to_string()));
}

#[test]
fn files_that_cannot_work_are_refused_before_the_run() {
    let abc = ["AAA", "BBB", "CCC"];
    let error = |symbols: &[&str], body: &str| {
        let spec = spec(symbols, body);
        spec.build().err().expect(body).to_string()
    };
    for (body, needle) in [
        ("", "needs every = \"month\""),
        (
            "every = 'month'\nweights = { AAA = '60%', BBB = '30%', CCC = '20%' }",
            "add up to 110%",
        ),
        (
            "every = 'month'\nweights = { AAA = '60%' }",
            "names AAA, but the run has AAA, BBB, CCC",
        ),
        (
            "every = 'month'\nweights = { AAA = '60%', aaa = '1%' }",
            "two weights",
        ),
        (
            "every = 'month'\nweights = { AAA = '60' }",
            "must be a percentage",
        ),
        ("every = 'month'\nweights = 'best'", "is not known"),
        (
            "every = 'month'\ntop = 4\nrank_by = 'return(5)'",
            "from 1 to the number of symbols",
        ),
        ("every = 'month'\ntop = 2", "belong together"),
        ("every = 'month'\nrank_by = 'return(5)'", "belong together"),
        ("drift = '5%'\nhold_if = ['close > 1']", "need every"),
        (
            "every = 'month'\nhold_if = ['close >']",
            "hold_if item 1 \"close >\", character 8",
        ),
        (
            "every = 'month'\ntop = 1\nrank_by = 'sma(5) > 1'",
            "rank_by \"sma(5) > 1\", character 8",
        ),
        (
            "every = 'month'\ntop = 1\nrank_by = '5'",
            "the same for every symbol",
        ),
        ("every = 'month'\nsize = '10%'", "`size` can't be used"),
        (
            "every = 'month'\ntrailing_stop_pct = '10'",
            "`trailing_stop_pct` can't be used",
        ),
        (
            "every = 'month'\nexit_after_bars = 10",
            "`exit_after_bars` can't be used",
        ),
        (
            "every = 'month'\nstop_loss_pct = '8'",
            "`stop_loss_pct` can't be used",
        ),
        (
            "every = 'month'\ntake_profit_pct = '20'",
            "`take_profit_pct` can't be used",
        ),
        (
            "every = 'month'\nwait_after_exit = 5",
            "`wait_after_exit` can't be used",
        ),
    ] {
        let message = error(&abc, body);
        assert!(message.contains(needle), "{body}: {message}");
    }
    assert!(error(&[], "every = 'month'").contains("has to know its symbols"));
    assert!(error(&["AAA", "TCS.NS"], "every = 'month'").contains("same currency"));
    let other = "name = 'x'\nkind = 'sma_cross'\norder_qty = '1'\nevery = 'month'";
    let other: TomlStrategySpec = toml::from_str(other).unwrap();
    let message = other.build().err().unwrap().to_string();
    assert!(message.contains("`every` needs kind"), "{message}");

    // A third of the account is above a limit of 25%, and so is one of two chosen symbols.
    let equal = spec(&abc, "every = 'month'");
    let message = equal
        .check_limits(&limits(dec!(25)))
        .unwrap_err()
        .to_string();
    assert!(message.contains("AAA is 33.33%"), "{message}");
    assert!(equal.check_limits(&limits(dec!(34))).is_ok());
    let top = spec(&abc, "every = 'month'\ntop = 2\nrank_by = 'return(5)'");
    assert!(top.check_limits(&limits(dec!(49))).is_err());
    assert!(equal.with_size("10%").is_err());
}

#[test]
fn the_example_baskets_load_and_pass_the_default_limits() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/strategies");
    let events = market(700);
    let ids = SYMBOLS.map(id);
    for name in ["quarterly_basket", "momentum_basket"] {
        let path = dir.join(format!("{name}.toml"));
        let spec = resolve_strategy_spec(path.to_str().unwrap(), Qty::new(Decimal::ONE))
            .unwrap()
            .with_symbols(&ids);
        spec.check_limits(&limits(dec!(25))).unwrap();
        let mut cfg = cfg(dec!(100000), CostModel::us_zero());
        cfg.risk_limits = limits(dec!(25));
        assert!(!run(&spec, &events, &cfg).fills.is_empty(), "{name}");
    }
}

/// The fills after `from`, as (symbol, day counted from 30 January, side, quantity).
fn fills_from(result: &ReplayResult, from: i64) -> Vec<(String, i64, Side, Decimal)> {
    let rows = fills(result).into_iter();
    rows.map(|(symbol, day, side, qty)| (symbol.to_string(), day - JAN_30, side, qty.normalize()))
        .filter(|(_, day, ..)| *day >= from)
        .collect()
}

/// AAA, BBB and CCC on consecutive days: price and volume of each, or no bar at price 0.
fn trio(rows: &[[(i64, i64); 3]]) -> Vec<MarketEvent> {
    let mut out = Vec::new();
    for (day, row) in (JAN_30..).zip(rows) {
        for (symbol, (price, volume)) in ["AAA", "BBB", "CCC"].into_iter().zip(row) {
            if *price > 0 {
                let price = Decimal::from(*price);
                let MarketEvent::Bar(mut bar) = bar(symbol, day, price, price) else {
                    unreachable!()
                };
                bar.volume = Decimal::from(*volume);
                out.push(MarketEvent::Bar(bar));
            }
        }
    }
    out
}

const MUCH: i64 = 100_000_000;
const DRIFT: &str = "drift = '10%'\nweights = { AAA = '40%', BBB = '30%', CCC = '20%' }";

/// CCC triples on day 2 and gets a sell order. From day 3 on its bars are `ccc`. AAA triples on day 25.
fn a_sale_that_does_not_end(ccc: impl Fn(i64) -> (i64, i64)) -> Vec<MarketEvent> {
    let rows: Vec<_> = (0..40)
        .map(|day| {
            let aaa = if day < 25 { 100 } else { 300 };
            let ccc = match day {
                0 | 1 => (100, MUCH),
                2 => (300, MUCH),
                _ => ccc(day),
            };
            [(aaa, MUCH), (100, MUCH), ccc]
        })
        .collect();
    trio(&rows)
}

/// Trades in a paper account, as `run` books them, and the cash at the end.
fn paper(spec: &TomlStrategySpec, events: &[MarketEvent], cash: Decimal) -> (Vec<Fill>, Decimal) {
    let mut account = PaperBackplane::open_in_memory().unwrap();
    account.deposit(Money::new(cash, Currency::USD)).unwrap();
    account.set_allow_short(false);
    let mut broker = PaperBroker::new(&mut account, limits(dec!(100)), Currency::USD);
    let mut strategy = spec.clone().build().unwrap();
    let clock = SimulatedClock::new(0);
    let mut seq = 0;
    for event in events {
        clock.advance_to(event.ts_ns()).unwrap();
        step(strategy.as_mut(), &mut broker, event, &clock, &mut seq).unwrap();
    }
    let mut fills = account.recent_fills(usize::MAX >> 1).unwrap();
    fills.reverse();
    let cash = account.cash_balances().unwrap()[0].amount;
    (fills, cash)
}

#[test]
fn a_sale_that_does_not_end_does_not_stop_the_drift_rule() {
    let spec = spec(&["AAA", "BBB", "CCC"], DRIFT);
    let models = [FillModel::Fixed, FillModel::default()];
    let gone = |_| (0, 0);
    let suspended = |_| (300, 0);
    let thin = |_| (300, 10);
    for (name, events, models) in [
        ("no more bars", a_sale_that_does_not_end(gone), &models[..]),
        (
            "bars without a trade",
            a_sale_that_does_not_end(suspended),
            &models[1..],
        ),
        (
            "one share a day",
            a_sale_that_does_not_end(thin),
            &models[1..],
        ),
    ] {
        for model in models {
            let cfg = ReplayConfig {
                fill_model: *model,
                ..cfg(dec!(100000), CostModel::none())
            };
            let result = run(&spec, &events, &cfg);
            let late = fills_from(&result, 25);
            let sold = late
                .iter()
                .find(|(s, _, side, _)| s == "AAA" && *side == Sell);
            assert_eq!(sold.map(|f| f.1), Some(26), "{name}, {model:?}: {late:?}");
        }
    }
}

#[test]
fn a_share_that_trades_again_is_sold_once_and_only_its_cash_is_spent() {
    // CCC has no bar from day 3 to day 29. Its order fills when it is back.
    let events = a_sale_that_does_not_end(|day| (if day < 30 { 0 } else { 300 }, MUCH));
    let spec = spec(&["AAA", "BBB", "CCC"], DRIFT);
    let mut fixed_cfg = cfg(dec!(100000), CostModel::us_zero());
    let fixed = run(&spec, &events, &fixed_cfg);
    fixed_cfg.fill_model = FillModel::default();
    let limited = run(&spec, &events, &fixed_cfg);
    for result in [&fixed, &limited] {
        let ccc: Vec<_> = fills_from(result, 3)
            .into_iter()
            .filter(|(symbol, ..)| symbol == "CCC")
            .collect();
        // 200 at 300 are 60,000 of 140,000; a fifth of that is 93 shares.
        assert_eq!(ccc[0], ("CCC".into(), 30, Sell, dec!(107)), "{ccc:?}");
        assert!(ccc[1..].iter().all(|f| f.2 == Buy), "sold twice: {ccc:?}");
        let cash = cash_path(dec!(100000), &result.fills);
        assert!(cash.iter().all(|c| *c >= Decimal::ZERO), "{cash:?}");
    }
    let mut expected = fixed.fills;
    let (mut paper, _) = paper(&spec, &events, dec!(100000));
    for fill in paper.iter_mut().chain(&mut expected) {
        fill.venue_order_id.clear();
    }
    assert_eq!(paper, expected);
}

#[test]
fn cash_of_a_sale_held_up_by_a_day_without_trading_is_spent_when_it_comes() {
    let much = (100, MUCH);
    let mut rows = vec![[much, much, much]; 2];
    rows.push([much, much, (300, MUCH)]);
    rows.push([much, much, (300, 0)]);
    rows.extend(vec![[much, much, (300, MUCH)]; 4]);
    let body = "drift = '10%'\nweights = { AAA = '50%', BBB = '25%', CCC = '20%' }";
    let cfg = ReplayConfig {
        fill_model: FillModel::default(),
        ..cfg(dec!(100000), CostModel::none())
    };
    let result = run(&spec(&["AAA", "BBB", "CCC"], body), &trio(&rows), &cfg);
    let late = fills_from(&result, 3);
    let row = |symbol: &str, day, side, qty| (symbol.to_string(), day, side, Decimal::from(qty));
    assert_eq!(
        late,
        [
            // The order of day 2 finds no trade on day 3.
            row("CCC", 4, Sell, 107),
            // 200 AAA and 100 BBB are missing, but 95% of the 5,000 in cash buys only a part.
            row("AAA", 4, Buy, 31),
            row("BBB", 4, Buy, 15),
            // The sale paid for the rest. Its size cost a little, so both goals are one share lower.
            row("AAA", 5, Buy, 168),
            row("BBB", 5, Buy, 84),
        ]
    );
}

/// A weekly basket whose CCC triples on day 4, a Monday, and gets a sell order for 107 of its 200
/// shares. From day 5 on, its price and volume are `ccc`, and the price of AAA is `aaa`.
fn a_sale_that_waits_for_the_next_week(
    aaa: impl Fn(i64) -> i64,
    ccc: impl Fn(i64) -> (i64, i64),
) -> Vec<MarketEvent> {
    let rows: Vec<_> = (0..16)
        .map(|day| match day {
            0..4 => [(100, MUCH); 3],
            4 => [(100, MUCH), (100, MUCH), (300, MUCH)],
            _ => [(aaa(day), MUCH), (100, MUCH), ccc(day)],
        })
        .collect();
    trio(&rows)
}

const WEEKLY: &str = "every = 'week'\nweights = { AAA = '40%', BBB = '30%', CCC = '20%' }";

fn sales_of_ccc(result: &ReplayResult) -> Vec<(i64, Decimal)> {
    let all = fills_from(result, 0).into_iter();
    all.filter(|(symbol, _, side, _)| symbol == "CCC" && *side == Sell)
        .map(|(_, day, _, qty)| (day, qty))
        .collect()
}

#[test]
fn a_sale_still_waiting_on_a_rebalance_date_gets_the_new_quantity() {
    let cfg = ReplayConfig {
        fill_model: FillModel::default(),
        ..cfg(dec!(100000), CostModel::none())
    };
    let spec = spec(&["AAA", "BBB", "CCC"], WEEKLY);
    // Nothing trades in CCC until day 12, and on day 11 the next week begins.
    let sold = |price| {
        let waits = |day| (price, if day < 12 { 0 } else { MUCH });
        let events = a_sale_that_waits_for_the_next_week(|_| 100, waits);
        sales_of_ccc(&run(&spec, &events, &cfg))
    };
    // 600 in cash, 454 AAA, 340 BBB and 200 CCC at 150 are 110,000. A fifth of that is 146 CCC.
    assert_eq!(sold(150), [(12, dec!(54))]);
    // At 100 the account is worth 100,000, and the 200 CCC are right as they are.
    assert_eq!(sold(100), []);
}

#[test]
fn a_waiting_sale_of_a_share_without_bars_gets_the_new_quantity_too() {
    // CCC has no bar from day 5 to day 13. AAA doubles, so a fifth of the account is more CCC.
    let ccc = |day| (if day < 14 { 0 } else { 300 }, MUCH);
    let events = a_sale_that_waits_for_the_next_week(|_| 200, ccc);
    let spec = spec(&["AAA", "BBB", "CCC"], WEEKLY);
    let replayed = run(&spec, &events, &cfg(dec!(100000), CostModel::us_zero()));
    let sold = sales_of_ccc(&replayed);
    // Day 12 is the first finished day of the week. The account is worth just under 180,000, because
    // the buys cost a little, and a fifth of that is 119 CCC at the last price of 300.
    assert_eq!(sold.first(), Some(&(14, dec!(81))), "{sold:?}");

    let (mut paper, _) = paper(&spec, &events, dec!(100000));
    let mut expected = replayed.fills;
    // Orders that fill at one open are booked bar by bar on paper.
    for fills in [&mut paper, &mut expected] {
        fills.iter_mut().for_each(|f| f.venue_order_id.clear());
        fills.sort_by(|a, b| a.client_order_id.cmp(&b.client_order_id));
    }
    assert_eq!(paper, expected);
}

#[test]
fn a_sydney_basket_trades_on_the_first_day_of_the_week() {
    // Weekdays from Monday, 20 January 2025. In summer Sydney opens at 23:00 UTC of the day before.
    let days = (20_108..20_160).filter(|day| (day + 3) % 7 < 5);
    let events: Vec<MarketEvent> = (0..)
        .zip(days)
        .flat_map(|(n, day)| {
            // The weights move apart every day, so that every rebalance trades.
            [("BHP.AX", 100 + 5 * n), ("CBA.AX", 1_000)].map(|(symbol, price)| {
                let mut event = bar(symbol, day, price.into(), price.into());
                if let MarketEvent::Bar(bar) = &mut event {
                    bar.open_ts_ns = day * DAY_NS - DAY_NS / 24;
                    bar.close_ts_ns = bar.open_ts_ns + DAY_NS / 4 - 1;
                }
                event
            })
        })
        .collect();
    let spec = spec(&["BHP.AX", "CBA.AX"], "every = 'week'");
    let mut cfg = cfg(dec!(100_000), CostModel::none());
    cfg.initial_cash = Money::new(dec!(100_000), "AUD".parse().unwrap());
    let result = run(&spec, &events, &cfg);
    let sold = result.fills.iter().filter(|f| f.side == Sell);
    // Decided at the close of Monday, so filled when Tuesday opens. 1970-01-05 was a Monday.
    let weekdays: Vec<i64> = sold
        .map(|f| ((f.ts_ns + DAY_NS / 24) / DAY_NS - 4) % 7)
        .collect();
    assert!(
        weekdays.len() > 4 && weekdays.iter().all(|day| *day == 1),
        "{weekdays:?}"
    );
}
