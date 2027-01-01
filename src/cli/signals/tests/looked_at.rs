//! Rules that look at another symbol, such as a market index.

use super::*;
use crate::cli::references;
use crate::cli::signals::for_ai::checked;
use crate::cli::signals::log::keep;
use crate::cli::signals::scored::scores;
use std::collections::BTreeMap;
use stockwise_bus::holidays::{ExtraDay, ExtraDays, HolidayScope};
use stockwise_engine::volume::FillModel;
use stockwise_engine::{
    CostModel, FillTiming, LogEntry, ReplayConfig, ReplayResult, SignalLog, run_replay_after,
    split_warmup,
};
use stockwise_types::{Currency, MarketEvent, Money, RiskLimits};
use stockwise_venues::TimeFrame;
use stockwise_venues::backup::NOT_KEPT;

/// `examples/strategies/market_filter.toml`, or `None` in the Nix build, which has no examples.
fn example() -> Option<String> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/examples/strategies/market_filter.toml"
    );
    std::fs::read_to_string(path).ok()
}

/// In the market while the index is above 150.
const ABOVE: &str = "name='above'\nkind='rules'\nsize='10%'\nentry=['close > 50']\n\
                     filter=['close of ^NSEI > 150']\nexit=['close < 50']\n";

/// Bars of `symbol` up to `last` without the days in `closed`. The close of day `n` is `close(n)`.
fn moving(symbol: &str, last: &str, closed: &[&str], close: &dyn Fn(f64) -> f64) -> Vec<Bar> {
    let mut bars = series(&symbol.parse().unwrap(), FIRST, last, closed);
    for (n, bar) in (0_u32..).zip(&mut bars) {
        let price = Decimal::try_from(close(f64::from(n))).unwrap().round_dp(2);
        let price = Price::try_new(price).unwrap();
        (bar.open, bar.high, bar.low, bar.close) = (price, price, price, price);
        bar.volume = dec!(10_000_000);
    }
    bars
}

/// What `backtest` does with the rule on `share`, loaded as the command does.
async fn backtest(text: &str, feed: &Feed, vault: &TempVault, share: &[Bar]) -> ReplayResult {
    let spec = rule(text).with_symbols(&[share[0].instrument.clone()]);
    let warmup = spec.warmup_bars();
    let events = share.iter().cloned().map(MarketEvent::Bar).collect();
    let (earlier, events) = split_warmup(events, Some(midnight(FROM)), warmup);
    let ready = references::load(spec, feed, &vault.1, TimeFrame::D1, &events).await;
    let spec = ready.unwrap().spec;
    let config = ReplayConfig {
        initial_cash: Money::new(dec!(100_000), Currency::INR),
        cost_model: CostModel::for_instrument(&share[0].instrument),
        risk_limits: RiskLimits {
            max_order_notional: dec!(1_000_000_000),
            max_position_weight_pct: dec!(1_000),
            max_daily_loss: dec!(1_000_000_000),
            kill_switch_armed: false,
        },
        allow_short: false,
        fill_timing: FillTiming::NextOpen,
        fill_model: FillModel::default(),
        dividends: Default::default(),
    };
    let mut strategy = spec.build_warm(&earlier, config.initial_cash).unwrap();
    run_replay_after(strategy.as_mut(), &earlier, &events, &config).unwrap()
}

/// What the trades of a backtest say after each day of `bars` but the last: an order fills at the next open.
fn by_day(result: &ReplayResult, bars: &[Bar]) -> BTreeMap<String, &'static str> {
    let filled = |day: &str| result.fills.iter().find(|f| day_of(f.ts_ns) == day);
    let mut held = false;
    let mut all = BTreeMap::new();
    for two in bars.windows(2) {
        let [day, next] = [&two[0], &two[1]].map(|bar| day_of(bar.open_ts_ns));
        if let Some(fill) = filled(&day) {
            held = fill.side == Side::Buy;
        }
        let word = match (filled(&next).map(|fill| fill.side), held) {
            (Some(Side::Buy), _) => "ENTER",
            (Some(Side::Sell), _) => "EXIT",
            (None, true) => "HOLD",
            (None, false) => "OUT",
        };
        all.insert(day, word);
    }
    all
}

/// The example, checked after every day of half a year, against one backtest over all of them. `closed` are days
/// without a price of the index. Returns how often each answer came, and how often only the index kept a rule from
/// buying.
async fn compare(
    index: &str,
    closed: &[&str],
    extra: &ExtraDays,
    allowed: &dyn Fn(&str, &ShareSignalOrReason<'_>) -> bool,
) -> (BTreeMap<&'static str, usize>, usize) {
    let text = example().unwrap().replace("^NSEI", index);
    let last = "2026-06-30";
    let wave = |middle: f64, size: f64, days: f64| {
        move |n: f64| middle + size * (n * std::f64::consts::TAU / days).sin()
    };
    let shares = [("INFY.NS", 17.0), ("TCS.NS", 23.0), ("LT.NS", 41.0)];
    let mut all = moving(index, last, closed, &wave(20_000.0, 900.0, 61.0));
    if index != "^NSEI" {
        all.extend(moving("^NSEI", last, &[], &|_| 100.0));
    }
    for (symbol, days) in shares {
        all.extend(moving(symbol, last, &[], &wave(1_000.0, 80.0, days)));
    }
    let mut feed = Feed::new(&format!("{last}T12:00:00Z"), &[all.clone()]);
    let (mut want, mut unfiltered) = (BTreeMap::new(), BTreeMap::new());
    for (symbol, _) in shares {
        let own = |b: &&Bar| b.instrument.symbol() == symbol;
        let bars: Vec<Bar> = all.iter().filter(own).cloned().collect();
        let vault = TempVault::new(&format!("compare-{index}-{symbol}"));
        let result = backtest(&text, &feed, &vault, &bars).await;
        want.insert(symbol, by_day(&result, &bars));
        let alone = "name='a'\nkind='rules'\nsize='20%'\nentry=['close crosses above sma(50)']\n\
                     exit=['close < sma(50)']";
        let result = backtest(alone, &feed, &vault, &bars).await;
        unfiltered.insert(symbol, by_day(&result, &bars));
    }
    assert_ne!(want, unfiltered);

    let vault = TempVault::new(&format!("compare-{index}"));
    let mut seen: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut held_off = 0;
    let days: Vec<String> = want["INFY.NS"].keys().cloned().collect();
    for day in days.iter().filter(|day| day.as_str() > "2026-01-12") {
        feed.now_ns = at(&format!("{day}T12:00:00Z"));
        let symbols = shares.map(|(symbol, _)| symbol);
        for row in rows_with(&feed, &vault, &text, &symbols, extra).await {
            let symbol = row.id.symbol();
            assert!(allowed(day, &row.tested()), "{symbol} on {day}");
            let Ok(signal) = row.tested() else {
                *seen.entry("NO ANSWER").or_default() += 1;
                continue;
            };
            let word = signal.answer.word();
            assert_eq!(word, want[symbol][day], "{symbol} on {day}");
            *seen.entry(word).or_default() += 1;
            // Only the index kept it from the buy that the rule without a filter makes.
            if signal.held_off.as_ref().is_some_and(|why| why.only) {
                assert_eq!(unfiltered[symbol][day], "ENTER", "{symbol} on {day}");
                held_off += 1;
            }
        }
    }
    (seen, held_off)
}

type ShareSignalOrReason<'a> = Result<&'a stockwise_engine::ShareSignal, &'a str>;

/// The one difference from a backtest: on a day on which the shares traded, a missing price of their index is a
/// gap, and a signal does not guess. The backtest uses the value before.
#[tokio::test]
async fn a_check_says_each_day_what_the_backtest_does_or_that_the_index_has_a_gap() {
    if example().is_none() {
        return;
    }
    let gaps = ["2026-02-04", "2026-03-04", "2026-03-20", "2026-04-15"];
    let allowed = |day: &str, said: &ShareSignalOrReason<'_>| match said {
        Ok(_) => !gaps.contains(&day),
        Err(why) => gaps.contains(&day) && why.contains("^NSEI, which the rules look at: no price"),
    };
    let (seen, held_off) = compare("^NSEI", &gaps, &ExtraDays::default(), &allowed).await;
    assert_eq!(seen["NO ANSWER"], 12, "{seen:?}");
    assert!(seen.len() == 5 && seen.values().all(|n| *n > 3), "{seen:?}");
    assert!(held_off > 0);
}

/// An index abroad had holidays of its own. Its last value counts then, as in the backtest, and the answer says so
/// on the day on which its price would have counted.
#[tokio::test]
async fn a_check_says_each_day_what_the_backtest_does_when_the_market_of_the_index_was_closed() {
    if example().is_none() {
        return;
    }
    let closed = ["2026-02-04", "2026-03-04", "2026-04-15"];
    let told = ["2026-02-05", "2026-03-05", "2026-04-16"];
    let allowed = |day: &str, said: &ShareSignalOrReason<'_>| {
        let Ok(signal) = said else { return false };
        let notes = signal.assessment.warnings.iter();
        let notes = notes.filter(|w| w.contains("because its market was closed (Made up)"));
        notes.count() == usize::from(told.contains(&day))
    };
    let extra = us_holidays(&closed);
    let (seen, held_off) = compare("^GSPC", &closed, &extra, &allowed).await;
    assert!(seen.len() == 4 && seen.values().all(|n| *n > 3), "{seen:?}");
    assert!(held_off > 0);
}

fn us_holidays(days: &[&str]) -> ExtraDays {
    let day = |day: &&str| ExtraDay {
        scope: HolidayScope::Us,
        date: day.parse().unwrap(),
        name: "Made up".into(),
        session: None,
    };
    ExtraDays::new(days.iter().map(day).collect())
}

async fn rows_with(
    feed: &Feed,
    vault: &TempVault,
    text: &str,
    symbols: &[&str],
    extra: &ExtraDays,
) -> Vec<Row> {
    let ids: Vec<InstrumentId> = symbols.iter().map(|s| s.parse().unwrap()).collect();
    let (spec, from_ns, clock) = (rule(text), midnight(FROM), || feed.now_ns);
    let paying = (&spec, PriceList::Usual);
    let (vault, now_ns) = (&vault.1, feed.now_ns);
    check_rule(feed, vault, paying, extra, &ids, from_ns, now_ns, &clock).await
}

fn market(index: i64, last: &str) -> Feed {
    let index = move |_| f64::from(i32::try_from(index).unwrap());
    let bars = [
        moving("INFY.NS", "2026-03-05", &[], &|_| 100.0),
        moving("TCS.NS", "2026-03-05", &[], &|_| 100.0),
        moving("^NSEI", last, &[], &index),
    ];
    Feed::new(NOW, &bars)
}

#[tokio::test]
async fn the_index_is_named_when_it_is_why_nothing_is_bought() {
    let vault = TempVault::new("market-why");
    let feed = market(140, "2026-03-05");
    let one = rows(&feed, &vault, ABOVE, &["INFY.NS"]).await;
    let card = output::human(&one, &rule(ABOVE), midnight(FROM)).replace('\n', " ");
    let card = card.split_whitespace().collect::<Vec<_>>().join(" ");
    let why = "your rule would give a buy signal now, but `close of ^NSEI > 150` does not hold";
    assert!(card.contains("OUT") && card.contains(why), "{card}");
    let json = output::json(&one, &rule(ABOVE), 0);
    let share = &json["shares"][0];
    let conditions = json!(["`close of ^NSEI > 150` does not hold"]);
    assert_eq!(share["no_buy_because"], conditions);
    assert_eq!(share["would_buy_otherwise"], true);

    // A list says it once.
    let two = rows(&feed, &vault, ABOVE, &["INFY.NS", "TCS.NS"]).await;
    let list = output::human(&two, &rule(ABOVE), midnight(FROM));
    assert_eq!(list.matches("your rule would give").count(), 1, "{list}");
    assert!(list.contains("INFY.NS, TCS.NS: your rule would"), "{list}");

    // Above 150 it is no reason.
    let vault = TempVault::new("market-why-not");
    let held = rows(&market(160, "2026-03-05"), &vault, ABOVE, &["INFY.NS"]).await;
    assert_eq!(held[0].tested().unwrap().answer, Answer::Hold);
    let json = output::json(&held, &rule(ABOVE), 0);
    assert!(json["shares"][0]["no_buy_because"].is_null());
}

/// Check INFY with a rule on `text`, and save the answer. Returns the row and what the log has.
async fn checked_and_kept(
    tag: &str,
    feed: &Feed,
    text: &str,
    symbol: &str,
    extra: &ExtraDays,
) -> (Row, Vec<LogEntry>) {
    let vault = TempVault::new(tag);
    let mut rows = rows_with(feed, &vault, text, &[symbol], extra).await;
    let log = vault.0.join("signals.db");
    keep(&mut rows, &rule(text), &log, feed.now_ns);
    let saved = SignalLog::open_existing(&log).unwrap();
    let saved = saved.map_or_else(Vec::new, |log| log.entries().unwrap());
    (rows.remove(0), saved)
}

/// No share trades in New York, so only the calendar tells that the index lacks a day.
#[tokio::test]
async fn an_index_abroad_that_lacks_its_last_day_is_no_answer() {
    let text = ABOVE.replace("^NSEI", "^GSPC");
    let usual = ExtraDays::default();
    let feed_with = |bars: Vec<Bar>| {
        let mut feed = market(160, "2026-03-05");
        feed.bars.extend(bars);
        feed
    };
    let index = |last: &str, closed: &[&str]| moving("^GSPC", last, closed, &|_| 160.0);

    // When Mumbai closes on 5 March, the newest session that is over in New York is that of 4 March.
    let feed = feed_with(index("2026-03-04", &[]));
    let (row, saved) = checked_and_kept("abroad-there", &feed, &text, "INFY.NS", &usual).await;
    let signal = row.tested().unwrap();
    assert_eq!((&signal.answer, saved.len()), (&Answer::Hold, 1));
    assert_eq!(signal.assessment.warnings, [] as [String; 0]);

    // It is late, or it has a gap before a newer day, which does not count yet.
    let why = "prices for ^GSPC, which the rules look at: no price for 4 Mar 2026";
    for bars in [
        index("2026-03-03", &[]),
        index("2026-03-05", &["2026-03-04"]),
    ] {
        let mut feed = feed_with(bars);
        feed.now_ns = at("2026-03-05T23:00:00Z");
        let (row, saved) = checked_and_kept("abroad-late", &feed, &text, "INFY.NS", &usual).await;
        assert_eq!(row.tested().unwrap_err(), why);
        assert!(saved.is_empty() && row.saved.is_none());
    }

    // On a known holiday there is nothing to wait for.
    let feed = feed_with(index("2026-03-03", &[]));
    let closed = us_holidays(&["2026-03-04"]);
    let (row, saved) = checked_and_kept("abroad-closed", &feed, &text, "INFY.NS", &closed).await;
    let signal = row.tested().unwrap();
    assert_eq!((&signal.answer, saved.len()), (&Answer::Hold, 1));
    let note = "^GSPC has no price for 4 Mar 2026 because its market was closed (Made up), so the rule uses the \
                one of 3 Mar 2026, as a backtest does";
    assert_eq!(signal.assessment.warnings, [note]);
}

/// Both orders of the same conditions find the share in London that is a day behind.
#[tokio::test]
async fn the_order_of_the_looked_at_symbols_changes_nothing() {
    let london = |symbol: &str, last: &str| {
        let mut bars = moving(symbol, last, &[], &|_| 160.0);
        for bar in &mut bars {
            let pence = QuoteUnit::from_feed("GBp").unwrap();
            bar.instrument = bar.instrument.clone().with_unit(pence);
        }
        bars
    };
    let feed_with = |vodafone: &str| {
        let bars = [
            moving("AAPL", "2026-03-05", &[], &|_| 100.0),
            moving("^GSPC", "2026-03-05", &[], &|_| 100.0),
            london("VOD.L", vodafone),
            london("HSBC.L", "2026-03-05"),
        ];
        Feed::new("2026-03-05T22:00:00Z", &bars)
    };
    let (late, whole) = (feed_with("2026-03-04"), feed_with("2026-03-05"));
    for (n, (first, second)) in [("VOD.L", "HSBC.L"), ("HSBC.L", "VOD.L")]
        .into_iter()
        .enumerate()
    {
        let two = format!("filter=['close of {first} > 150', 'close of {second} > 150']");
        let text = ABOVE.replace("filter=['close of ^NSEI > 150']", &two);
        let usual = ExtraDays::default();
        let tag = format!("order-{n}");
        let (row, saved) = checked_and_kept(&tag, &late, &text, "AAPL", &usual).await;
        assert_eq!(
            row.tested().unwrap_err(),
            "prices for VOD.L, which the rules look at: no price for 5 Mar 2026"
        );
        assert!(saved.is_empty());
        let tag = format!("order-whole-{n}");
        let (row, _) = checked_and_kept(&tag, &whole, &text, "AAPL", &usual).await;
        assert_eq!(row.tested().unwrap().answer, Answer::Hold);
    }
}

/// Another symbol of the same market shows that it was open, whatever a list of holidays says.
#[tokio::test]
async fn a_price_of_the_same_market_wins_over_a_listed_holiday() {
    let two = "filter=['close of ^GSPC > 150', 'close of KO > 150']";
    let text = ABOVE.replace("filter=['close of ^NSEI > 150']", two);
    let mut feed = market(160, "2026-03-05");
    feed.bars
        .extend(moving("^GSPC", "2026-03-03", &[], &|_| 160.0));
    feed.bars
        .extend(moving("KO", "2026-03-04", &[], &|_| 160.0));
    let closed = us_holidays(&["2026-03-04"]);
    let (row, _) = checked_and_kept("listed-open", &feed, &text, "INFY.NS", &closed).await;
    let why = "prices for ^GSPC, which the rules look at: no price for 4 Mar 2026";
    assert_eq!(row.tested().unwrap_err(), why);
}

/// A coin trades on a Saturday, and New York does not.
#[tokio::test]
async fn a_weekend_of_the_index_is_named_for_a_coin() {
    let text = ABOVE.replace("^NSEI", "^GSPC");
    let bars = [
        moving("BTC-USD", "2026-03-07", &[], &|_| 100.0),
        moving("^GSPC", "2026-03-06", &[], &|_| 160.0),
    ];
    let feed = Feed::new("2026-03-08T12:00:00Z", &bars);
    let usual = ExtraDays::default();
    let (row, _) = checked_and_kept("weekend", &feed, &text, "BTC-USD", &usual).await;
    let signal = row.tested().unwrap();
    assert_eq!(signal.answer, Answer::Hold);
    let note = "^GSPC has no price for 7 Mar 2026 because its market was closed, so the rule uses the one of \
                6 Mar 2026, as a backtest does";
    let warnings = &signal.assessment.warnings;
    assert!(warnings.iter().any(|w| w == note), "{warnings:?}");
}

/// The share has its official close and the index does not.
#[tokio::test]
async fn an_index_close_that_is_not_official_is_told_and_saved_as_such() {
    let text = ABOVE.replace("^NSEI", "^CNXIT");
    let mut feed = market(160, "2026-03-05");
    let index = moving("^CNXIT", "2026-03-05", &[], &|_| 160.0);
    let (last, before) = index.split_last().unwrap();
    feed.bars.extend(before.to_vec());
    feed.unofficial = Some(last.clone());
    let usual = ExtraDays::default();
    let (row, saved) = checked_and_kept("unofficial", &feed, &text, "INFY.NS", &usual).await;
    assert!(!row.unofficial && row.ref_unofficial);
    let share = output::json(&[row], &rule(&text), 0)["shares"][0].clone();
    assert_eq!(share["signal"], "hold");
    assert_eq!(share["official_close"], false);
    let warnings = share["warnings"].as_array().unwrap();
    let told = |w: &&Value| {
        let text = w.as_str().unwrap();
        text.contains("the official close of AUTO:^CNXIT on 2026-03-05 is not published yet")
    };
    assert_eq!(warnings.iter().filter(told).count(), 1, "{warnings:?}");
    assert!(saved.len() == 1 && !saved[0].official_close);
}

/// The AI server and the signal log work with such a file, too.
#[tokio::test]
async fn an_app_gets_the_same_answer_and_it_is_saved() {
    let vault = TempVault::new("market-ai");
    let file = vault.0.join("above.toml");
    std::fs::write(&file, ABOVE).unwrap();
    let feed = market(140, "2026-03-05");
    let request = Request {
        spec: super::super::rule(file.to_str().unwrap()).unwrap(),
        ids: vec!["INFY.NS".parse().unwrap()],
        file: None,
        from_ns: midnight(FROM),
    };
    let (log, clock) = (vault.0.join("signals.db"), || feed.now_ns);
    let days = stockwise_bus::holidays::ExtraDays::default();
    let paying = (PriceList::Usual, &days);
    let told = checked(
        &feed,
        &vault.1,
        paying,
        &request,
        Ok(&log),
        feed.now_ns,
        &clock,
    )
    .await;
    let share = &told["shares"][0];
    assert_eq!(share["signal"], "out");
    assert_eq!(share["would_buy_otherwise"], true);
    assert_eq!(share["saved"], "new");

    // `signal list` and `signal score` find it by the file.
    let wanted = super::super::wanted(&[], file.to_str(), true, None).unwrap();
    let saved = SignalLog::open_existing(&log).unwrap().unwrap();
    let saved = saved.entries().unwrap();
    assert!(saved.len() == 1 && wanted.fits(&saved[0]));
    let usual = PriceList::Usual;
    let scores = scores(&feed, &vault.1, &saved, &wanted, usual, feed.now_ns).await;
    assert_eq!(scores.rules.len(), 1);
    let score = crate::cli::signals::scored::human(&scores, &saved, &wanted);
    let score = score.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        score.contains("above") && score.contains("checked on 1 day for 1 share"),
        "{score}"
    );
}

/// The share is from Yahoo and the index from Massive, whose prices may not be kept in any form.
#[tokio::test]
async fn an_answer_with_an_index_from_the_second_source_is_not_saved() {
    let now_ns = crate::cli::history::now_ns();
    let vault = TempVault::new("market-massive");
    let router = with_massive(&vault.0).await;
    let text =
        "name='a'\nkind='rules'\nsize='10%'\nentry=['close of KO > 1']\nexit=['close < 1']\n";
    let spec = rule(text);
    let extra = stockwise_bus::holidays::ExtraDays::default();
    let ids = ["AAPL".parse().unwrap()];
    let from_ns = (now_ns.div_euclid(DAY_NS) - 200) * DAY_NS;
    let paying = (&spec, PriceList::Usual);
    let clock = || now_ns;
    let mut rows = check_rule(
        &router, &vault.1, paying, &extra, &ids, from_ns, now_ns, &clock,
    )
    .await;
    assert!(!rows[0].ref_instead.is_empty());
    let signal = rows[0].tested().unwrap();
    let warnings = signal.assessment.warnings.join(" ");
    assert!(warnings.contains("KO"), "{warnings}");
    rows[0].instead = None;
    let log = vault.0.join("signals.db");
    assert_eq!(keep(&mut rows, &spec, &log, now_ns), None);
    assert_eq!(rows[0].saved, Some(Err(NOT_KEPT)));
    assert!(!log.exists());
}
