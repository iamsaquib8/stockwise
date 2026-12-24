//! Backtests with several symbols: a fill at the open knows no later price, and names do not matter.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use stockwise_engine::{
    CostModel, DividendSet, FillTiming, ReplayConfig, ReplayResult, TomlStrategySpec, run_replay,
};
use stockwise_types::{
    Bar, Currency, Dividend, InstrumentId, MarketEvent, Money, Price, RiskLimits, Side,
};

const DAY: i64 = 86_400 * 1_000_000_000;
const HOUR: i64 = DAY / 24;
const OPEN: i64 = DAY * 29 / 48;
const RULES: &str =
    "name='r'\nkind='rules'\nsize='25%'\nentry=['close > open']\nexit=['close < 1']";

fn px(price: Decimal) -> Price {
    Price::try_new(price).unwrap()
}

/// A daily bar as Yahoo stamps it: 24 hours from its open.
fn bar(symbol: &str, open_ts_ns: i64, ohlc: [Decimal; 4]) -> MarketEvent {
    let [open, high, low, close] = ohlc.map(px);
    MarketEvent::Bar(Bar {
        instrument: symbol.parse().unwrap(),
        open_ts_ns,
        close_ts_ns: open_ts_ns + DAY - 1,
        open,
        high,
        low,
        close,
        volume: dec!(1000),
    })
}

fn days(symbol: &str, opens_at: i64, prices: &[(i64, i64)]) -> Vec<MarketEvent> {
    let bars = (1..).zip(prices).map(|(day, &(open, close))| {
        let (o, c) = (Decimal::from(open), Decimal::from(close));
        bar(symbol, day * DAY + opens_at, [o, o.max(c), o.min(c), c])
    });
    bars.collect()
}

fn cfg(max_daily_loss: Decimal) -> ReplayConfig {
    ReplayConfig {
        initial_cash: Money::new(dec!(100_000), Currency::USD),
        cost_model: CostModel::us_zero(),
        risk_limits: RiskLimits {
            max_order_notional: dec!(100_000),
            max_position_weight_pct: dec!(100),
            max_daily_loss,
            kill_switch_armed: false,
        },
        allow_short: false,
        fill_timing: FillTiming::NextOpen,
        fill_model: stockwise_engine::FillModel::Fixed,
        dividends: DividendSet::default(),
    }
}

fn run(text: &str, ids: &[&str], events: &[MarketEvent], cfg: &ReplayConfig) -> ReplayResult {
    let ids: Vec<InstrumentId> = ids.iter().map(|s| s.parse().unwrap()).collect();
    let spec = toml::from_str::<TomlStrategySpec>(text).unwrap();
    let mut strategy = spec.with_symbols(&ids).build().unwrap();
    let mut events = events.to_vec();
    events.sort_by_key(MarketEvent::ts_ns);
    run_replay(strategy.as_mut(), &events, cfg).unwrap()
}

/// `held` is bought on day 2. BBB signals on day 3 and is due at the open of day 4.
fn two(held: &str, bbb_opens_at: i64, held_prices: [(i64, i64); 5]) -> ReplayResult {
    let bbb = [(100, 100), (100, 100), (99, 100), (100, 90), (90, 90)];
    let mut events = days(held, OPEN, &held_prices);
    events.extend(days("BBB", bbb_opens_at, &bbb));
    events.sort_by_key(|e| (e.ts_ns(), e.instrument().to_string()));
    run(RULES, &[], &events, &cfg(dec!(5_000)))
}

/// Day and quantity of each fill, without the name.
fn fills(result: &ReplayResult) -> Vec<(i64, Decimal, Decimal)> {
    let fills = result.fills.iter();
    fills
        .map(|f| {
            (
                f.ts_ns / DAY,
                f.fill_qty.as_decimal(),
                f.fill_price.as_decimal(),
            )
        })
        .collect()
}

#[test]
fn a_fill_at_the_open_does_not_know_that_days_close() {
    for bbb_opens_at in [OPEN, OPEN + HOUR, OPEN - HOUR] {
        let calm = [(99, 100), (100, 100), (100, 110), (110, 110), (110, 110)];
        let mut falls = calm;
        falls[3].1 = 80;
        falls[4] = (80, 80);
        let want = fills(&two("AAA", bbb_opens_at, calm));
        assert_eq!(want.len(), 2);
        for held in ["AAA", "ZZZ"] {
            let got = two(held, bbb_opens_at, falls);
            assert_eq!(fills(&got), want, "{held} {bbb_opens_at}");
            assert_eq!(got.rejected_orders, 0);
        }
    }
}

#[test]
fn an_order_stopped_by_the_daily_loss_at_its_fill_is_counted() {
    // The held share opens 21% lower, which is known when the buy is due.
    let gap = [(99, 100), (100, 100), (100, 100), (79, 79), (79, 79)];
    let got = two("AAA", OPEN, gap);
    assert_eq!(got.fills.len(), 1);
    assert_eq!(got.rejected_orders, 1);
    let rule = got.reject_reasons.keys().next().unwrap();
    assert!(rule.contains("daily loss"), "{rule}");
}

#[test]
fn a_coin_in_euros_is_sized_like_one_in_dollars() {
    let text = "name='r'\nkind='rules'\nsize='25%'\nentry=['close > 1']\nexit=['close < 1']";
    let bought = |symbol: &str, currency| {
        let events = days(symbol, 0, &[(90_000, 90_000); 3]);
        let mut cfg = cfg(dec!(5_000));
        cfg.initial_cash.currency = currency;
        fills(&run(text, &[], &events, &cfg))
    };
    let dollars = bought("BTC-USD", Currency::USD);
    assert_eq!(dollars[0].1, dec!(0.27777777));
    assert_eq!(bought("BTC-EUR", Currency::EUR), dollars);
    assert_eq!(bought("BTC-INR", Currency::INR), dollars);
}

/// The top four change on April 1. The sells fill on April 2, when the other two holdings fall so
/// far that the daily loss limit refuses the buys.
#[test]
fn a_basket_tries_its_refused_buys_again() {
    let ids = ["AAA", "BBB", "CCC", "DDD", "EEE", "FFF"];
    let text = "name='b'\nkind='rebalance'\nevery='month'\ntop=4\nrank_by='return(1)'";
    let march = [104, 103, 102, 101, 100, 100];
    let april = [104, 103, 110, 109, 108, 107];
    let fallen = [104, 103, 95, 94, 108, 107];
    let mut events = Vec::new();
    let mut last = [100; 6];
    // 20147 is 2025-02-28 and 20179 is April 1.
    for day in 20_147..20_190 {
        let prices = match day {
            20_147 => [100; 6],
            20_148..20_179 => march,
            20_179 => april,
            _ => fallen,
        };
        for ((id, open), close) in ids.iter().zip(last).zip(prices) {
            let (o, c) = (Decimal::from(open), Decimal::from(close));
            events.push(bar(id, day * DAY + OPEN, [o, o.max(c), o.min(c), c]));
        }
        last = prices;
    }
    let mut cfg = cfg(dec!(5_000));
    cfg.risk_limits.max_position_weight_pct = dec!(25);
    let result = run(text, &ids, &events, &cfg);
    assert!(result.rejected_orders > 0);
    let spent: Decimal = result
        .fills
        .iter()
        .map(|f| f.side.sign() * f.fill_qty.as_decimal() * f.fill_price.as_decimal())
        .sum();
    let cash = dec!(100_000) - spent;
    assert!(cash < result.final_equity / dec!(10), "{cash} is not spent");
}

/// AAA's 40% is above the position limit of 25%, so its buy is refused whenever it is tried. The
/// others move by `bbb` and `ccc` a day, for 60 days of one quarter.
fn with_a_refused_share(drift: &str, bbb: i64, ccc: i64) -> ReplayResult {
    let text = format!(
        "name='b'\nkind='rebalance'\nevery='quarter'\n{drift}\n[weights]\nAAA='40%'\nBBB='15%'\nCCC='15%'"
    );
    let mut events = Vec::new();
    // 20179 is 2025-04-01.
    for (id, start, step) in [("AAA", 100, 0), ("BBB", 200, bbb), ("CCC", 100, ccc)] {
        let close = |n: i64| start + step * n.max(0);
        let prices: Vec<_> = (0..60).map(|n| (close(n - 1), close(n))).collect();
        events.extend(days(id, 20_178 * DAY + OPEN, &prices));
    }
    let mut cfg = cfg(dec!(100_000));
    cfg.risk_limits.max_position_weight_pct = dec!(25);
    run(&text, &["AAA", "BBB", "CCC"], &events, &cfg)
}

#[test]
fn a_refused_share_does_not_make_the_rest_of_the_basket_trade_every_day() {
    let result = with_a_refused_share("", -2, 0);
    assert_eq!(result.fills.len(), 2, "one buy of BBB and one of CCC");
    // Also not when a refused share is always off its target.
    let result = with_a_refused_share("drift='5%'", -2, 0);
    assert!(result.fills.len() < 8, "{} fills", result.fills.len());
}

#[test]
fn a_refused_share_does_not_stop_the_drift_rule() {
    let result = with_a_refused_share("drift='5%'", 0, 3);
    let sold = |f: &stockwise_types::Fill| f.side == Side::Sell && f.instrument.symbol() == "CCC";
    assert!(result.fills.iter().any(sold), "CCC grew far past its 15%");
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> i64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n) as i64
    }
}

const FIVE: [&str; 5] = ["AAA", "BBB", "CCC", "DDD", "EEE"];

/// Random days. Those from `cut` on are other ones than without a cut, but the opens of day `cut`
/// stay when `keep_open`.
fn market(seed: u64, cut: i64, keep_open: bool) -> Vec<MarketEvent> {
    let mut events = Vec::new();
    for (k, id) in (0..).zip(FIVE) {
        let mut rng = Rng(seed * 7919 + k * 104_729 + 1);
        let mut other = Rng(seed * 31 + k + 999);
        let mut last = 10_000 + rng.below(9_000);
        for day in 1..=90 {
            let (gap, moved) = (rng.below(500) - 240, rng.below(900) - 440);
            let (up, down) = (rng.below(200), rng.below(200));
            let missing = rng.below(23) == 0;
            let mut open = last + last * gap / 10_000;
            let mut close = open + open * moved / 10_000;
            if day > cut || (day == cut && !keep_open) {
                open = last + last * (other.below(3_000) - 1_500) / 10_000;
            }
            if day >= cut {
                close = open + open * (other.below(4_000) - 2_000) / 10_000;
            }
            last = close.max(100);
            if !missing {
                let ohlc = [open, open.max(close) + up, open.min(close) - down, close];
                let ohlc = ohlc.map(|cents| Decimal::new(cents.max(1), 2));
                events.push(bar(id, (20_000 + day) * DAY + OPEN, ohlc));
            }
        }
    }
    events
}

#[test]
fn nothing_up_to_a_day_depends_on_what_comes_after_it() {
    let mut cfg = cfg(dec!(3_000));
    let paid = (0..12).map(|i| Dividend {
        instrument: FIVE[i % 5].parse().unwrap(),
        ex_ns: (20_005 + 7 * i as i64) * DAY + OPEN,
        amount: dec!(0.75),
    });
    cfg.dividends = DividendSet::new(true);
    cfg.dividends
        .add(&FIVE[0].parse().unwrap(), paid.collect(), true);
    let mut compared = 0;
    for text in [
        "name='a'\nkind='rules'\nsize='20%'\nentry=['close > highest(5)']\nexit=['close < lowest(4)']\ntrailing_stop_pct='6'",
        "name='c'\nkind='rebalance'\nevery='week'\ndrift='3%'\ntop=2\nrank_by='return(5)'",
        "name='e'\nkind='sma_cross'\nsize='30%'\nfast=2\nslow=5",
    ] {
        for seed in 1..=12 {
            let full = run(text, &FIVE, &market(seed, 999, false), &cfg);
            for (cut, keep_open) in [(20, false), (20, true), (47, true), (75, true)] {
                let changed = run(text, &FIVE, &market(seed, cut, keep_open), &cfg);
                // Fills at the open of day `cut` count only when those opens were kept.
                let end = (20_000 + cut + i64::from(keep_open)) * DAY;
                let known = |r: &ReplayResult| {
                    let fills = r.fills.iter().filter(|f| f.ts_ns < end).cloned();
                    fills.collect::<Vec<_>>()
                };
                compared += known(&full).len();
                assert_eq!(
                    known(&full),
                    known(&changed),
                    "{text} {seed} {cut} {keep_open}"
                );
            }
        }
    }
    assert!(compared > 1_000, "{compared}");
}
