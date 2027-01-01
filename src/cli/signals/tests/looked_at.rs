//! Rules that look at another symbol, such as a market index.

use super::*;
use crate::cli::references;
use crate::cli::signals::for_ai::checked;
use crate::cli::signals::log::keep;
use std::collections::BTreeMap;
use stockwise_engine::volume::FillModel;
use stockwise_engine::{
    CostModel, FillTiming, ReplayConfig, ReplayResult, run_replay_after, split_warmup,
};
use stockwise_types::{Currency, MarketEvent, Money, RiskLimits};
use stockwise_venues::TimeFrame;
use stockwise_venues::backup::NOT_KEPT;

const EXAMPLE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/examples/strategies/market_filter.toml"
));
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

/// The example with a market filter, checked after every day, against one backtest over all of them. The index had
/// holidays of its own, two of them on days that decide.
#[tokio::test]
async fn a_check_says_each_day_what_the_backtest_does() {
    let last = "2026-06-30";
    let wave = |middle: f64, size: f64, days: f64| {
        move |n: f64| middle + size * (n * std::f64::consts::TAU / days).sin()
    };
    let closed = ["2026-02-04", "2026-03-04", "2026-03-20", "2026-04-15"];
    let index = moving("^NSEI", last, &closed, &wave(20_000.0, 900.0, 61.0));
    let shares = [("INFY.NS", 17.0), ("TCS.NS", 23.0), ("LT.NS", 41.0)];
    let mut all = index;
    for (symbol, days) in shares {
        all.extend(moving(symbol, last, &[], &wave(1_000.0, 80.0, days)));
    }
    let mut feed = Feed::new(&format!("{last}T12:00:00Z"), &[all.clone()]);
    let mut want = BTreeMap::new();
    let mut unfiltered = BTreeMap::new();
    for (symbol, _) in shares {
        let own = |b: &&Bar| b.instrument.symbol() == symbol;
        let bars: Vec<Bar> = all.iter().filter(own).cloned().collect();
        let vault = TempVault::new(&format!("market-backtest-{symbol}"));
        let result = backtest(EXAMPLE, &feed, &vault, &bars).await;
        want.insert(symbol, by_day(&result, &bars));
        let alone = "name='a'\nkind='rules'\nsize='20%'\nentry=['close crosses above sma(50)']\n\
                     exit=['close < sma(50)']";
        let result = backtest(alone, &feed, &vault, &bars).await;
        unfiltered.insert(symbol, by_day(&result, &bars));
    }
    assert_ne!(want, unfiltered);

    let vault = TempVault::new("market-check");
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    let mut held_off = 0;
    let days: Vec<String> = want["INFY.NS"].keys().cloned().collect();
    for day in days.iter().filter(|day| day.as_str() > "2026-01-12") {
        feed.now_ns = at(&format!("{day}T12:00:00Z"));
        let symbols = shares.map(|(symbol, _)| symbol);
        for row in rows(&feed, &vault, EXAMPLE, &symbols).await {
            let (symbol, signal) = (row.id.symbol(), row.tested().unwrap());
            let word = signal.answer.word();
            assert_eq!(word, want[symbol][day], "{symbol} on {day}");
            *seen.entry(word).or_default() += 1;
            // Only the index kept it from the buy that the rule without a filter makes.
            if signal.held_off.as_ref().is_some_and(|why| why.only) {
                assert_eq!(unfiltered[symbol][day], "ENTER", "{symbol} on {day}");
                held_off += 1;
            }
            let about = signal.assessment.warnings.iter();
            let about = about
                .filter(|w| w.contains("^NSEI has no price for"))
                .count();
            assert_eq!(about, usize::from(closed.contains(&day.as_str())), "{day}");
        }
    }
    assert!(seen.len() == 4 && seen.values().all(|n| *n > 3), "{seen:?}");
    assert!(held_off > 0);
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

#[tokio::test]
async fn an_index_without_current_prices_is_no_answer() {
    let vault = TempVault::new("market-down");
    let mut feed = market(160, "2026-03-05");
    feed.now_ns = at("2026-03-04T12:00:00Z");
    let before = rows(&feed, &vault, ABOVE, &["INFY.NS"]).await;
    assert!(before[0].tested().is_ok());
    // The day before is saved, and today's could not be had.
    feed.now_ns = at(NOW);
    feed.down = vec!["^NSEI"];
    let after = rows(&feed, &vault, ABOVE, &["INFY.NS"]).await;
    assert_eq!(
        after[0].tested().unwrap_err(),
        "the rules look at ^NSEI, and its prices could not be updated: Yahoo Finance could not be reached"
    );
    feed.unknown = vec!["^NSEI"];
    feed.down.clear();
    let vault = TempVault::new("market-unknown");
    let after = rows(&feed, &vault, ABOVE, &["INFY.NS"]).await;
    let why = after[0].tested().unwrap_err();
    assert!(
        why.contains("^NSEI") && why.contains("does not know"),
        "{why}"
    );
}

/// The index had no session on the last day of the share, and one abroad that is not over yet is no gap.
#[tokio::test]
async fn a_day_without_a_bar_of_the_index_is_named() {
    let vault = TempVault::new("market-gap");
    let feed = market(160, "2026-03-04");
    let signal = rows(&feed, &vault, ABOVE, &["INFY.NS"]).await.remove(0);
    let signal = signal.tested().unwrap();
    assert_eq!(signal.answer, Answer::Hold);
    let note = "^NSEI has no price for 5 Mar 2026, so the rule uses the one of 4 Mar 2026, as a backtest does";
    assert!(signal.assessment.warnings.iter().any(|w| w == note));

    let abroad = ABOVE.replace("^NSEI", "^GSPC");
    for (last, gap) in [("2026-03-04", None), ("2026-03-03", Some("4 Mar 2026"))] {
        let vault = TempVault::new(&format!("market-abroad-{last}"));
        let mut feed = market(160, "2026-03-05");
        feed.bars.extend(moving("^GSPC", last, &[], &|_| 160.0));
        let rows = rows(&feed, &vault, &abroad, &["INFY.NS"]).await;
        let warnings = &rows[0].tested().unwrap().assessment.warnings;
        let notes: Vec<_> = warnings
            .iter()
            .filter(|w| w.contains("has no price for"))
            .collect();
        assert_eq!(notes.len(), usize::from(gap.is_some()), "{warnings:?}");
        assert!(gap.is_none_or(|day| notes[0].contains(day)), "{notes:?}");
    }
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
    let saved = stockwise_engine::SignalLog::open_existing(&log)
        .unwrap()
        .unwrap();
    let saved = saved.entries().unwrap();
    assert!(saved.len() == 1 && wanted.fits(&saved[0]));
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
    assert!(rows[0].looked_at_instead);
    let signal = rows[0].tested().unwrap();
    let warnings = signal.assessment.warnings.join(" ");
    assert!(warnings.contains("KO"), "{warnings}");
    rows[0].instead = None;
    let log = vault.0.join("signals.db");
    assert_eq!(keep(&mut rows, &spec, &log, now_ns), None);
    assert_eq!(rows[0].saved, Some(Err(NOT_KEPT)));
    assert!(!log.exists());
}
