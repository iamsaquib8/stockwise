//! Larger bars in a rule on smaller ones, such as `sma(30) on 1w` on daily bars. A larger bar counts only for
//! bars that begin after it is over, so that nothing of the future is known.

use chrono::{DateTime, Datelike, NaiveDate};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::BTreeMap;
use stockwise_engine::calendar::BarSize;
use stockwise_engine::{
    CostModel, DividendSet, FillModel, FillTiming, ReplayConfig, TomlStrategySpec, run_replay,
};
use stockwise_types::{Bar, Currency, InstrumentId, MarketEvent, Money, Price, RiskLimits, Side};

const MINUTE: i64 = 60 * 1_000_000_000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
/// Open and close in UTC in winter.
const TOKYO: (i64, i64) = (0, 6);
const NEW_YORK: (i64, i64) = (14, 21);
const COIN: (i64, i64) = (0, 24);

fn day(date: &str) -> i64 {
    i64::from(date.parse::<NaiveDate>().unwrap().to_epoch_days())
}

fn px(price: i64) -> Price {
    Price::try_new(price.into()).unwrap()
}

fn size(name: &str) -> BarSize {
    BarSize::parse(name).unwrap()
}

/// `(open, high, low, close, volume)`.
type Prices = (i64, i64, i64, i64, i64);

fn bar(symbol: &str, (open_ns, end_ns): (i64, i64), (o, h, l, c, v): Prices) -> Bar {
    Bar {
        instrument: symbol.parse().unwrap(),
        open_ts_ns: open_ns,
        close_ts_ns: end_ns - 1,
        open: px(o),
        high: px(h),
        low: px(l),
        close: px(c),
        volume: v.into(),
    }
}

fn daily(symbol: &str, (open, end): (i64, i64), day: i64, prices: Prices) -> Bar {
    let times = (day * DAY + open * HOUR, day * DAY + end * HOUR);
    bar(symbol, times, prices)
}

/// Numbers that look random and are the same each time.
struct Dice(u64);

impl Dice {
    fn below(&mut self, n: u64) -> i64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) % n) as i64
    }
}

/// Daily bars of `symbol` over `weeks` weeks from Monday 5 January 2026 on. One day in five is a holiday, so weeks
/// end and begin on every weekday, and some have no day at all.
fn with_holidays(symbol: &str, hours: (i64, i64), weeks: i64, seed: u64) -> Vec<Bar> {
    let mut dice = Dice(seed);
    let first = day("2026-01-05");
    let coin = hours == COIN;
    let mut close = 200;
    let mut out = Vec::new();
    for n in 0..weeks * 7 {
        let empty = !coin && (n % 7 > 4 || dice.below(5) == 0 || n / 7 == 6);
        if empty {
            continue;
        }
        let open = close + dice.below(9) - 4;
        close = (open + dice.below(31) - 15).max(50);
        let (high, low) = (
            open.max(close) + dice.below(6),
            open.min(close) - dice.below(6),
        );
        let prices = (open, high, low, close, 100 + dice.below(900));
        out.push(daily(symbol, hours, first + n, prices));
    }
    out
}

fn cfg() -> ReplayConfig {
    ReplayConfig {
        initial_cash: Money::new(dec!(100_000), Currency::USD),
        cost_model: CostModel::none(),
        risk_limits: RiskLimits {
            max_order_notional: dec!(1_000_000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(1_000_000),
            kill_switch_armed: false,
        },
        allow_short: false,
        // Fills on the bar that gave the signal, so the time of a fill is that of its signal.
        fill_timing: FillTiming::SameClose,
        fill_model: FillModel::Fixed,
        dividends: DividendSet::default(),
    }
}

fn spec(rules: &str) -> TomlStrategySpec {
    TomlStrategySpec::from_toml(&format!(
        "name = 'r'\nkind = 'rules'\norder_qty = '1'\n{rules}"
    ))
    .unwrap()
}

/// `(end of the bar, side)` of every order.
fn signals(spec: &TomlStrategySpec, bars: &[Bar], others: &[Bar]) -> Vec<(i64, Side)> {
    let events: Vec<_> = bars.iter().cloned().map(MarketEvent::Bar).collect();
    let mut strategy = spec
        .clone()
        .with_references(others.to_vec())
        .build()
        .unwrap();
    let result = run_replay(strategy.as_mut(), &events, &cfg()).unwrap();
    assert_eq!(result.rejected_orders, 0);
    result.fills.iter().map(|f| (f.ts_ns, f.side)).collect()
}

/// Whether `value` is at every one of `bars` what `want` says, which is asked with the position of the bar.
/// `None` means that it is not known yet.
fn is_always(
    value: &str,
    size: BarSize,
    bars: &[Bar],
    others: &[Bar],
    want: impl Fn(usize) -> Option<f64>,
) -> bool {
    // Another symbol has the wanted value as its close, on bars that end with those of the share.
    let answers = bars.iter().enumerate().filter_map(|(n, b)| {
        let close = Price::try_new(Decimal::try_from(want(n)?).unwrap().round_dp(6)).unwrap();
        Some(Bar {
            instrument: "ANSWER".parse().unwrap(),
            open: close,
            high: close,
            low: close,
            close,
            ..b.clone()
        })
    });
    let answers: Vec<_> = answers.collect();
    let first = answers.first().unwrap().close_ts_ns;
    let rules = spec(&format!(
        "entry = ['{value} > 0']\nexit = [{{ any_of = ['{value} > 1.00001 * close of ANSWER', \
         '{value} < 0.99999 * close of ANSWER'] }}]"
    ));
    let rules = rules
        .on_bars(size)
        .with_symbols(&[bars[0].instrument.clone()]);
    let others = [others, &answers].concat();
    // Bought once it is known, and never sold.
    signals(&rules, bars, &others) == [(first, Side::Buy)]
}

/// The weeks of `bars` as `(Monday, prices)`, without the first one.
fn weeks(bars: &[Bar]) -> Vec<(i64, Prices)> {
    let mut all: BTreeMap<i64, Prices> = BTreeMap::new();
    for b in bars {
        let int = |d: Decimal| i64::try_from(d).unwrap();
        let (o, h, l, c, v) = (
            int(b.open.as_decimal()),
            int(b.high.as_decimal()),
            int(b.low.as_decimal()),
            int(b.close.as_decimal()),
            int(b.volume),
        );
        let week = all.entry(monday(b)).or_insert((o, h, l, c, 0));
        *week = (week.0, week.1.max(h), week.2.min(l), c, week.4 + v);
    }
    all.into_iter().skip(1).collect()
}

fn monday(bar: &Bar) -> i64 {
    let date = DateTime::from_timestamp_nanos(bar.open_ts_ns).date_naive();
    let day = i64::from(date.to_epoch_days());
    day - i64::from(date.weekday().num_days_from_monday())
}

/// The core promise: on each day of a week a rule knows the weeks before it, and nothing of this one, also when
/// the week begins late, ends early or was left out by a holiday.
#[test]
fn each_day_sees_only_weeks_that_are_over() {
    let cases = [("AAPL", NEW_YORK), ("7203.T", TOKYO), ("BTC-USD", COIN)];
    for (n, (symbol, hours)) in (1..).zip(cases) {
        let bars = with_holidays(symbol, hours, 40, n);
        let weeks = weeks(&bars);
        let before = |n: usize| {
            let known = weeks.iter().filter(|(week, _)| *week < monday(&bars[n]));
            known.map(|(_, prices)| *prices).collect::<Vec<_>>()
        };
        let last = |n: usize, part: fn(Prices) -> i64| before(n).last().map(|w| part(*w) as f64);
        let is = |value: &str, want: &dyn Fn(usize) -> Option<f64>| {
            assert!(
                is_always(value, BarSize::DAY, &bars, &[], want),
                "{symbol}: {value}"
            );
        };
        is("open on 1w", &|n| last(n, |w| w.0));
        is("high on 1w", &|n| last(n, |w| w.1));
        is("low on 1w", &|n| last(n, |w| w.2));
        is("close on 1w", &|n| last(n, |w| w.3));
        is("volume on 1w", &|n| last(n, |w| w.4));
        is("sma(3) on 1w", &|n| {
            let known = before(n);
            let three = known.len().checked_sub(3)?;
            Some(known[three..].iter().map(|w| w.3 as f64).sum::<f64>() / 3.0)
        });
        is("close[2] on 1w", &|n| {
            let known = before(n);
            Some(known[known.len().checked_sub(3)?].3 as f64)
        });
        // The check itself notices one that knows the week that is still running.
        let running = |n: usize| {
            let known = weeks.iter().filter(|(week, _)| *week <= monday(&bars[n]));
            known.last().map(|(_, w)| w.3 as f64)
        };
        assert!(!is_always("close on 1w", BarSize::DAY, &bars, &[], running));
    }
}

/// With the later days cut off or changed, everything before them is decided the same.
#[test]
fn later_days_never_change_an_earlier_decision() {
    let rules = spec(
        "entry = ['close > sma(2) on 1w', 'close on 1w > low[1] on 1w']\n\
         exit = [{ any_of = ['close < sma(3) on 1w', 'close crosses below high on 1w'] }]",
    );
    let of = spec(
        "entry = ['close of ^GSPC > sma(2) on 1w of ^GSPC']\nexit = ['close of ^GSPC < sma(2) on 1w of ^GSPC']",
    );
    for seed in 1..4 {
        let bars = with_holidays("AAPL", NEW_YORK, 30, seed);
        let index = with_holidays("^GSPC", NEW_YORK, 30, seed + 50);
        let tokyo = with_holidays("7203.T", TOKYO, 30, seed + 70);
        for (rules, bars, others) in [
            (&rules, &bars, &[][..]),
            (&of, &bars, &index),
            (&of, &tokyo, &index),
        ] {
            let all = signals(rules, bars, others);
            assert!(all.len() > 6, "{all:?}");
            for cut in 1..bars.len() {
                let now = bars[cut - 1].close_ts_ns;
                let early: Vec<_> = all.iter().copied().filter(|(at, _)| *at <= now).collect();
                let known: Vec<_> = others
                    .iter()
                    .filter(|b| b.close_ts_ns <= now)
                    .cloned()
                    .collect();
                assert_eq!(signals(rules, &bars[..cut], &known), early, "cut at {cut}");
            }
        }
    }
}

/// Weeks of another symbol: each has its own holidays, and a coin's week ends on Sunday.
#[test]
fn weeks_of_another_symbol_count_once_they_are_over() {
    let cases = [
        ("AAPL", NEW_YORK, "^GSPC", NEW_YORK),
        ("7203.T", TOKYO, "^GSPC", NEW_YORK),
        ("AAPL", NEW_YORK, "7203.T", TOKYO),
        ("AAPL", NEW_YORK, "BTC-USD", COIN),
    ];
    for (n, (symbol, hours, other, theirs)) in (10..).zip(cases) {
        let bars = with_holidays(symbol, hours, 30, n);
        let others = with_holidays(other, theirs, 30, n + 100);
        let weeks = weeks(&others);
        let want = |n: usize| {
            let known = weeks.iter().filter(|(week, _)| *week < monday(&bars[n]));
            known.last().map(|(_, w)| w.3 as f64)
        };
        let value = format!("close on 1w of {other}");
        assert!(
            is_always(&value, BarSize::DAY, &bars, &others, want),
            "{symbol} looks at {other}"
        );
    }
    // A coin trades on Saturday, when the week of the shares is over.
    let bars = with_holidays("BTC-USD", COIN, 30, 5);
    let others = with_holidays("^GSPC", NEW_YORK, 30, 6);
    let weeks = weeks(&others);
    let want = |n: usize| {
        let saturday = |week: i64| week + 5;
        let today = bars[n].open_ts_ns / DAY;
        let known = weeks.iter().filter(|(week, _)| saturday(*week) <= today);
        known.last().map(|(_, w)| w.3 as f64)
    };
    assert!(is_always(
        "close on 1w of ^GSPC",
        BarSize::DAY,
        &bars,
        &others,
        want
    ));
}

/// Prices come to `run` one after the other, and to a backtest all at once.
#[test]
fn prices_that_come_one_by_one_give_the_same_decisions() {
    use stockwise_bus::{EventEnvelope, EventPriority, MonotonicSeq, SimulatedClock};
    use stockwise_engine::{PortfolioLedger, StrategyContext};
    let text = "entry = ['close of ^GSPC > sma(2) on 1w of ^GSPC', 'close > close on 1w']\nexit = ['close < 1']";
    let bars = with_holidays("7203.T", TOKYO, 30, 3);
    let index = with_holidays("^GSPC", NEW_YORK, 30, 4);
    // Without a position the strategy asks for one on every bar on which the rule holds.
    let asked = |known_before: bool| -> Vec<i64> {
        let given = if known_before {
            index.clone()
        } else {
            Vec::new()
        };
        let mut strategy = spec(text).with_references(given).build().unwrap();
        let ledger = PortfolioLedger::new();
        let (mut out, mut next, prices) = (Vec::new(), 0, BTreeMap::new());
        for bar in &bars {
            while !known_before
                && index
                    .get(next)
                    .is_some_and(|b| b.close_ts_ns <= bar.close_ts_ns)
            {
                strategy.on_reference(&index[next]);
                next += 1;
            }
            let clock = SimulatedClock::new(bar.close_ts_ns);
            let ctx = StrategyContext::new(&clock, &ledger, &prices);
            let event = MarketEvent::Bar(bar.clone());
            let env = EventEnvelope::new(
                MonotonicSeq(0),
                bar.close_ts_ns,
                EventPriority::Market,
                event,
            );
            if !strategy.on_event(&env, &ctx).is_empty() {
                out.push(bar.close_ts_ns);
            }
        }
        out
    };
    let backtest = asked(true);
    assert!(backtest.len() > 10 && backtest.len() < bars.len() - 10);
    assert_eq!(asked(false), backtest);
}

/// Minutes in New York: hours begin with the session, and prices from outside of it belong to none.
#[test]
fn hours_and_days_are_built_from_the_session() {
    let mut dice = Dice(8);
    let mut bars = Vec::new();
    // Bars of 30 minutes from an hour before the open (14:30 UTC) until an hour after the close (21:00).
    for n in (0..12).filter(|n| n % 7 < 5) {
        let day = day("2026-01-05") + n;
        for part in 0..17 {
            let open = day * DAY + 13 * HOUR + 30 * MINUTE + part * 30 * MINUTE;
            let price = 100 + dice.below(100);
            let prices = (price, price + 1, price - 1, price, 10);
            bars.push(bar("AAPL", (open, open + 30 * MINUTE), prices));
        }
    }
    let within = |b: &Bar| {
        let minute = b.open_ts_ns.rem_euclid(DAY) / MINUTE;
        (870..1260).contains(&minute).then_some((minute - 870) / 60)
    };
    let part_of = |b: &Bar, size: &str| {
        let day = b.open_ts_ns.div_euclid(DAY);
        within(b).map(|hour| (day, if size == "1h" { hour } else { 0 }))
    };
    for size_name in ["1h", "1d"] {
        let want = |n: usize| {
            let first = part_of(&bars[2], size_name);
            let ends = |b: &&Bar| {
                let (day, hour) = part_of(b, size_name).unwrap();
                match size_name {
                    "1h" => {
                        let end = 870 + (hour + 1) * 60;
                        day * DAY + end.min(1260) * MINUTE <= bars[n].open_ts_ns
                    }
                    _ => day < bars[n].open_ts_ns.div_euclid(DAY),
                }
            };
            let known = bars[..n].iter().filter(|b| part_of(b, size_name).is_some());
            let known = known
                .filter(ends)
                .filter(|b| part_of(b, size_name) != first);
            known
                .last()
                .map(|b| i64::try_from(b.close.as_decimal()).unwrap() as f64)
        };
        let value = format!("close on {size_name}");
        assert!(is_always(&value, size("30m"), &bars, &[], want), "{value}");
    }
}

#[test]
fn a_test_waits_long_enough_for_the_larger_bars() {
    let bars_of = |symbols: &[&str], bars: &str, value: &str| {
        let ids: Vec<InstrumentId> = symbols.iter().map(|s| s.parse().unwrap()).collect();
        let rules = spec(&format!(
            "entry = ['close > {value}']\nexit = ['close < 1']"
        ));
        let rules = rules.with_symbols(&ids).on_bars(size(bars));
        (rules.warmup_bars(), rules.reference_warmup_bars())
    };
    // Thirty weeks and the first one, which can lack its beginning, and the bar after them.
    assert_eq!(bars_of(&["AAPL"], "1d", "sma(30) on 1w"), (156, 0));
    assert_eq!(
        bars_of(&["AAPL", "BTC-USD"], "1d", "sma(30) on 1w"),
        (218, 0)
    );
    assert_eq!(bars_of(&["AAPL"], "1d", "sma(30) on 1w of ^NSEI"), (1, 156));
    assert_eq!(bars_of(&["AAPL"], "1d", "close[2] on 1w"), (21, 0));
    // Seven hourly bars in a day of New York.
    assert_eq!(bars_of(&["AAPL"], "1h", "sma(3) on 1d"), (29, 0));
    assert_eq!(bars_of(&["AAPL"], "5m", "sma(3) on 1h"), (49, 0));
    // It is enough wherever in the week the bars begin, and with every day traded not one too many.
    let rules = spec("entry = ['sma(3) on 1w > 0']\nexit = ['close < 1']");
    let first = day("2026-01-05");
    let all: Vec<_> = (0..60)
        .filter(|n| n % 7 < 5)
        .map(|n| daily("AAPL", NEW_YORK, first + n, (100, 100, 100, 100, 1)))
        .collect();
    let needed: Vec<_> = (0..5)
        .map(|from| {
            let at = signals(&rules, &all[from..], &[])[0].0;
            all[from..]
                .iter()
                .position(|b| b.close_ts_ns == at)
                .unwrap()
                + 1
        })
        .collect();
    assert_eq!(needed, [21, 20, 19, 18, 17]);
    assert_eq!(rules.warmup_bars(), 21);
}

#[test]
fn a_size_that_is_not_larger_is_refused_with_a_reason() {
    let why = |bars: &str, symbol: &str, entry: &str| {
        let rules = spec(&format!("entry = ['{entry}']\nexit = ['close < 1']"));
        let rules = rules.on_bars(BarSize::parse(bars).unwrap());
        let rules = rules
            .with_symbols(&[symbol.parse().unwrap()])
            .with_references(Vec::new());
        rules
            .build()
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default()
    };
    for (bars, entry) in [
        ("1d", "close > sma(3) on 1w"),
        ("5m", "close > sma(3) on 1h"),
        ("1h", "close > open on 1d of ^GSPC"),
    ] {
        assert_eq!(why(bars, "AAPL", entry), "", "{entry} on {bars}");
    }
    for (bars, entry, part) in [
        (
            "1d",
            "close > sma(3) on 1h",
            "`sma(3) on 1h` looks at bars that are not larger than the `1d` bars",
        ),
        ("1d", "close > sma(3) on 1d", "use `1w` after `on`"),
        ("1w", "close > sma(3) on 1w", "leave out `on`"),
        (
            "1h",
            "close > sma(3) on 30m of ^GSPC",
            "use `1d` or `1w` after `on`",
        ),
        (
            "1d",
            "close > sma(3) on 2w",
            "`2w` is not a bar size: use `5m`",
        ),
        (
            "1d",
            "close > sma(3) on week",
            "expected a bar size after `on`, such as 1w",
        ),
        (
            "1d",
            "close > sma(3) of ^GSPC on 1w",
            "as in `sma(3) on 1w of ^GSPC`",
        ),
        (
            "1d",
            "close > sma(3) on 1w[2]",
            "the bar offset before `on`, as in `sma(3)[1] on 1w`",
        ),
    ] {
        let why = why(bars, "AAPL", entry);
        assert!(why.contains(part), "{entry} on {bars}: {why}");
    }
}

#[test]
fn the_size_stays_in_labels_and_nearby_settings() {
    let rules = spec(
        "entry = ['close > sma(20) on 1w', 'close > sma(10)']\nexit = ['close < sma(20)[1] on 1w of ^NSEI']",
    );
    assert_eq!(
        rules.params_label(),
        "sma(20) on 1w sma(10) sma(20)[1] on 1w of ^NSEI"
    );
    let near: Vec<_> = rules.with_references(Vec::new()).parameter_neighbourhood();
    let labels: Vec<_> = near.iter().map(TomlStrategySpec::params_label).collect();
    // The windows of weeks and of days are no shorter and longer one of a pair, so all of them stay.
    assert_eq!(labels.len(), 11, "{labels:?}");
    assert_eq!(labels[1], "sma(10) on 1w sma(10) sma(20)[1] on 1w of ^NSEI");
    assert!(near.into_iter().all(|spec| spec.build().is_ok()));
}
