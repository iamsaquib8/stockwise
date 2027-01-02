//! Whether a ranking was any good, on made-up prices whose answer is known.

use rust_decimal::Decimal;
use rust_decimal::prelude::FromPrimitive;
use rust_decimal_macros::dec;
use std::collections::BTreeMap;
use stockwise_engine::screen_score::{
    MIN_PERIODS, RankRecord, RankVerdict, Ranking, past_rankings, rank_record, saved_rankings,
};
use stockwise_engine::signal_score::SharePrices;
use stockwise_engine::{
    CostModel, Every, ListKind, SavedRow, SavedScreen, Status, TomlStrategySpec,
};
use stockwise_types::{Bar, Currency, Dividend, InstrumentId, Price};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
/// Monday, 1 January 2024, counted from 1970-01-01.
const FIRST: i64 = 19_723;

type Prices = BTreeMap<InstrumentId, SharePrices>;

fn id(symbol: &str) -> InstrumentId {
    symbol.parse().unwrap()
}

/// Two letters for each number.
fn name(n: usize) -> String {
    let letter = |n: usize| char::from(b'A' + u8::try_from(n).unwrap());
    format!("Q{}{}", letter(n / 26), letter(n % 26))
}

fn bar(symbol: &str, day: i64, close: f64) -> Bar {
    let price = Price::try_new(Decimal::from_f64(close).unwrap().round_dp(6)).unwrap();
    let open_ts_ns = day * DAY_NS + DAY_NS * 29 / 48;
    Bar {
        instrument: id(symbol),
        open_ts_ns,
        close_ts_ns: open_ts_ns + DAY_NS / 4,
        open: price,
        high: price,
        low: price,
        close: price,
        volume: dec!(1000),
    }
}

fn share(bars: Vec<Bar>, cost_model: CostModel) -> SharePrices {
    SharePrices {
        bars,
        dividends: Vec::new(),
        index: None,
        cost_model,
    }
}

/// `count` symbols on `days` days. `step` gives the change of each one on each day, in percent.
fn market(
    count: usize,
    days: i64,
    cost: &CostModel,
    mut step: impl FnMut(usize, i64) -> f64,
) -> Prices {
    let one = |n: usize| {
        let mut close = 100.0;
        let bars = (FIRST..FIRST + days).map(|day| {
            close *= 1.0 + step(n, day) / 100.0;
            bar(&name(n), day, close)
        });
        (id(&name(n)), share(bars.collect(), cost.clone()))
    };
    (0..count).map(one).collect()
}

/// Numbers from -1 to 1 without a pattern, the same on each run.
fn noise(seed: u64) -> impl FnMut() -> f64 {
    let mut state = seed * 7_919 + 17;
    move || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) as f64 / f64::from(1_u32 << 30) - 1.0
    }
}

fn spec(body: &str) -> TomlStrategySpec {
    let text = format!("name = 'x'\nkind = 'rebalance'\nevery = 'month'\ntop = 2\n{body}");
    TomlStrategySpec::from_toml(&text).unwrap()
}

fn judged(rule: &str, prices: &Prices) -> RankRecord {
    let rankings = past_rankings(&spec(rule), prices, FIRST * DAY_NS).unwrap();
    rank_record(&rankings, &[], 0, prices, Currency::USD)
}

#[test]
fn a_ranking_that_knows_who_rises_is_ahead_and_luck_is_not() {
    // The higher the number, the faster it rises, with some noise around it.
    let mut luck = noise(1);
    let trend = market(30, 1_000, &CostModel::none(), |n, _| {
        n as f64 * 0.01 + luck() * 0.5
    });
    let record = judged("rank_by = 'return(60)'", &trend);
    assert!(record.periods >= MIN_PERIODS, "{record:?}");
    assert_eq!(record.groups.len(), 3);
    let averages: Vec<f64> = record
        .groups
        .iter()
        .map(|group| group.average_pct)
        .collect();
    assert!(
        averages[0] > averages[1] && averages[1] > averages[2],
        "{averages:?}"
    );
    assert_eq!(record.verdict, RankVerdict::Ahead, "{record:?}");

    // On prices without a pattern the same rule must hardly ever look good.
    let mut ahead = 0;
    for seed in 2..42 {
        let mut luck = noise(seed);
        let prices = market(15, 900, &CostModel::none(), |_, _| luck() * 2.0);
        let record = judged("rank_by = 'return(60)'", &prices);
        assert!(record.periods >= MIN_PERIODS);
        ahead += usize::from(record.verdict == RankVerdict::Ahead);
    }
    assert!(ahead <= 5, "{ahead} of 40 random lists looked good");
}

#[test]
fn many_tries_and_charges_make_a_lead_smaller() {
    let rule = "rank_by = 'return(60)'";
    let build = |cost: &CostModel| {
        let mut luck = noise(7);
        market(30, 1_000, cost, |n, _| n as f64 * 0.002 + luck() * 1.2)
    };
    let free = build(&CostModel::none());
    let rankings = past_rankings(&spec(rule), &free, FIRST * DAY_NS).unwrap();
    let nearby: Vec<Vec<Ranking>> = (spec(rule)
        .with_symbols(&free.keys().cloned().collect::<Vec<_>>()))
    .parameter_neighbourhood()
    .iter()
    .filter(|one| one.every == Some(Every::Month))
    .map(|one| past_rankings(one, &free, FIRST * DAY_NS).unwrap())
    .collect();
    let alone = rank_record(&rankings, &[], 0, &free, Currency::USD);
    let many = rank_record(&rankings, &nearby, 20, &free, Currency::USD);
    assert_eq!((alone.tries, many.tries), (1, 1 + nearby.len() + 20));
    assert!(many.confidence < alone.confidence, "{many:?}");
    assert!(many.overfit.is_some() && alone.overfit.is_none());

    let charged = build(&CostModel::crypto_bps(dec!(50)));
    let charged = judged(rule, &charged);
    assert!(charged.points < alone.points, "{charged:?}");
    assert_eq!(charged.groups[0].average_pct, alone.groups[0].average_pct);
    assert!(charged.groups[0].after_costs_pct < charged.groups[0].average_pct);
}

/// The choices of `days`, each with the same symbols: the one with the highest number first.
fn fixed(count: usize, days: &[i64]) -> Vec<Ranking> {
    let symbols: Vec<_> = (0..count).map(|n| (id(&name(n)), Some(n as f64))).collect();
    let one = |day: &i64| Ranking {
        decided_ns: (day + 1) * DAY_NS,
        symbols: symbols.clone(),
    };
    days.iter().map(one).collect()
}

#[test]
fn a_period_goes_from_open_to_open_with_dividends() {
    // Everything stands still, but the best symbol doubles on the last day of the period and pays 10 before.
    let mut prices = market(15, 60, &CostModel::none(), |_, _| 0.0);
    let best = id(&name(14));
    let share = prices.get_mut(&best).unwrap();
    for bar in &mut share.bars[31..] {
        let double = Price::try_new(dec!(200)).unwrap();
        (bar.open, bar.high, bar.low, bar.close) = (double, double, double, double);
    }
    let paid = |day: i64, amount| Dividend {
        instrument: best.clone(),
        ex_ns: (FIRST + day) * DAY_NS + DAY_NS * 29 / 48,
        amount,
    };
    // The one of the day on which it is bought goes to somebody else.
    share.dividends = vec![paid(1, dec!(50)), paid(20, dec!(10)), paid(32, dec!(70))];
    let record = rank_record(
        &fixed(15, &[FIRST, FIRST + 30]),
        &[],
        0,
        &prices,
        Currency::USD,
    );
    assert_eq!(record.periods, 1);
    // 100% and 10% for one of five, and for one of fifteen.
    assert!(
        (record.groups[0].average_pct - 22.0).abs() < 1e-9,
        "{record:?}"
    );
    assert!((record.list.unwrap().average_pct - 110.0 / 15.0).abs() < 1e-9);
    assert_eq!(record.verdict, RankVerdict::TooFew);
    assert_eq!(record.confidence, None);
}

#[test]
fn a_symbol_that_lost_its_prices_counts_with_its_last_one() {
    let mut prices = market(15, 60, &CostModel::none(), |_, _| 0.0);
    let best = id(&name(14));
    let share = prices.get_mut(&best).unwrap();
    share.bars.truncate(11);
    share.bars[10] = bar(&name(14), FIRST + 10, 20.0);
    let record = rank_record(
        &fixed(15, &[FIRST, FIRST + 30]),
        &[],
        0,
        &prices,
        Currency::USD,
    );
    assert!(
        (record.groups[0].average_pct + 16.0).abs() < 1e-9,
        "{record:?}"
    );
    assert_eq!(record.gone.iter().collect::<Vec<_>>(), [&best]);
}

#[test]
fn few_symbols_give_no_groups_and_a_few_winners_are_named() {
    let prices = market(14, 200, &CostModel::none(), |_, _| 0.1);
    let record = rank_record(
        &fixed(14, &[FIRST, FIRST + 30, FIRST + 60]),
        &[],
        0,
        &prices,
        Currency::USD,
    );
    assert_eq!((record.periods, record.too_small), (0, 2));
    assert!(record.groups.is_empty() && record.list.is_none());
    assert_eq!(record.verdict, RankVerdict::TooFew);

    // Of ten symbols in the best group one makes the whole lead.
    let prices = market(
        30,
        200,
        &CostModel::none(),
        |n, _| if n == 29 { 1.0 } else { 0.0 },
    );
    let record = rank_record(
        &fixed(30, &[FIRST, FIRST + 30, FIRST + 60]),
        &[],
        0,
        &prices,
        Currency::USD,
    );
    assert_eq!(record.few.len(), 3);
    assert_eq!(record.few[0], id(&name(29)));
}

#[test]
fn a_choice_knows_nothing_of_later_days() {
    let mut luck = noise(3);
    let prices = market(16, 400, &CostModel::none(), |_, _| luck());
    let rule = "rank_by = 'score'\nhold_if = ['close > sma(20)']\n[score]\n'return(30)' = '50%'\n'-atr(10) / close' = '50%'";
    let all = past_rankings(&spec(rule), &prices, FIRST * DAY_NS).unwrap();
    for cut in [100, 217, 333] {
        let mut early = prices.clone();
        for share in early.values_mut() {
            share.bars.truncate(cut);
        }
        let some = past_rankings(&spec(rule), &early, FIRST * DAY_NS).unwrap();
        assert_eq!(some[..], all[..some.len()], "{cut}");
    }
}

#[test]
fn saved_screens_count_once_in_a_period_and_from_when_they_were_made() {
    let row = |symbol: &str, status, rank, close| SavedRow {
        symbol: id(symbol),
        kind: "listed".into(),
        status,
        place: None,
        rank,
        why: String::new(),
        day: None,
        close,
        official_close: None,
        days_to_sell: None,
        source: "yahoo".into(),
        change: None,
        figures: Vec::new(),
        parts: Vec::new(),
        extension_atr: None,
    };
    let screen = |day: &str, made_at_ns| SavedScreen {
        format: 1,
        day: day.parse().unwrap(),
        made_at_ns,
        list: "x".into(),
        list_kind: ListKind::File,
        currency: Currency::USD,
        strategy: "x".into(),
        settings: String::new(),
        settings_hash: String::new(),
        version: String::new(),
        amount: None,
        top: None,
        keep: None,
        rows: vec![
            row("AAA", Status::NoRoom, Some(2.0), Some(dec!(1))),
            row("BBB", Status::Out, Some(9.0), Some(dec!(1))),
            row("CCC", Status::NoAnswer, None, None),
        ],
    };
    let at = |time: &str| -> i64 {
        let time: chrono::DateTime<chrono::Utc> = time.parse().unwrap();
        time.timestamp_nanos_opt().unwrap()
    };
    // The third is from the morning of 1 April in New York, with the prices of the day before, and the first from the evening
    // of 2 March, when it is the 3rd in UTC.
    let made = [
        at("2026-03-03T02:00:00Z"),
        at("2026-03-20T21:00:00Z"),
        at("2026-04-01T12:00:00Z"),
        at("2026-04-02T21:00:00Z"),
    ];
    let saved = [
        screen("2026-03-20", made[1]),
        screen("2026-04-02", made[3]),
        screen("2026-03-02", made[0]),
        screen("2026-03-31", made[2]),
    ];
    let found = saved_rankings(&saved.iter().collect::<Vec<_>>(), Every::Month);
    let decided: Vec<i64> = found.iter().map(|one| one.decided_ns).collect();
    assert_eq!(decided, [made[0], made[2]]);
    // One that did not pass has no rank, and one without a price was not there.
    assert_eq!(
        found[0].symbols,
        [(id("AAA"), Some(2.0)), (id("BBB"), None)]
    );
}

#[test]
fn a_list_with_a_coin_is_ranked_on_a_day_of_the_shares() {
    let weekday = |day: i64| (day - FIRST) % 7 < 5;
    let mut prices = market(15, 260, &CostModel::none(), |n, _| n as f64 * 0.01);
    for share in prices.values_mut() {
        share
            .bars
            .retain(|bar| weekday(bar.open_ts_ns.div_euclid(DAY_NS)));
    }
    // This one has no price on Monday, 1 July 2024.
    let first_of_july = FIRST + 182;
    let late = prices.get_mut(&id(&name(3))).unwrap();
    late.bars
        .retain(|bar| bar.open_ts_ns.div_euclid(DAY_NS) != first_of_july);
    let coin = (FIRST..FIRST + 260).map(|day| bar("BTC-USD", day, 100.0));
    prices.insert(id("BTC-USD"), share(coin.collect(), CostModel::none()));

    let rule = spec("rank_by = 'return(5)'");
    let found = past_rankings(&rule, &prices, (FIRST + 31) * DAY_NS).unwrap();
    let days: Vec<i64> = found
        .iter()
        .map(|one| one.decided_ns.div_euclid(DAY_NS) - FIRST)
        .collect();
    // From February to September. June begins on a Saturday and September on a Sunday, so they wait for Monday.
    assert_eq!(days, [31, 60, 91, 121, 154, 183, 213, 245]);
}

#[test]
fn more_tries_count_also_without_nearby_settings() {
    let mut luck = noise(7);
    let prices = market(30, 1_000, &CostModel::none(), |n, _| {
        n as f64 * 0.002 + luck() * 1.2
    });
    let rankings = past_rankings(&spec("rank_by = 'return(60)'"), &prices, FIRST * DAY_NS).unwrap();
    let sure = |others| {
        let record = rank_record(&rankings, &[], others, &prices, Currency::USD);
        record.confidence.unwrap()
    };
    assert!(sure(1) < sure(0) && sure(20) < sure(1), "{}", sure(1));
}

#[test]
fn only_results_of_the_same_months_are_compared() {
    let prices = market(15, 1_000, &CostModel::none(), |n, day| {
        (n as i64 * day % 7) as f64 * 0.1
    });
    let days: Vec<i64> = (0..32).map(|n| FIRST + 30 * n).collect();
    // Too few symbols pass in one of the months.
    let without = |month: usize| {
        let mut all = fixed(15, &days);
        all[month].symbols[0].1 = None;
        all
    };
    let record = |nearby| rank_record(&without(5), &[nearby], 0, &prices, Currency::USD);
    let (same, other) = (record(without(5)), record(without(9)));
    assert_eq!((same.periods, same.too_small), (30, 1));
    assert!(same.overfit.is_some());
    assert_eq!(other.overfit, None);
    assert_eq!(other.tries, 2);
}

/// Prices of 15 symbols on `days` days. On the last one the best symbol opens at twice its price and closes at four times.
fn jump_at_the_end(days: i64) -> Prices {
    let mut prices = market(15, days, &CostModel::none(), |_, _| 0.0);
    let best = prices.get_mut(&id(&name(14))).unwrap();
    let last = best.bars.last_mut().unwrap();
    let price = |value| Price::try_new(value).unwrap();
    (last.open, last.low) = (price(dec!(200)), price(dec!(200)));
    (last.high, last.close) = (price(dec!(400)), price(dec!(400)));
    prices
}

#[test]
fn a_period_is_over_only_when_its_symbols_could_be_sold() {
    let choices = fixed(15, &[FIRST, FIRST + 30, FIRST + 59]);
    let record = |prices: &Prices| rank_record(&choices, &[], 0, prices, Currency::USD);
    // The last choice was made at the close of the newest day. Nobody could sell after it.
    let today = record(&jump_at_the_end(60));
    assert_eq!((today.periods, today.too_small), (1, 0), "{today:?}");
    assert!(today.gone.is_empty(), "{:?}", today.gone);
    // A day later the period counts, with the open of that day: 100% for one of five, half of it in each of two periods.
    let tomorrow = record(&jump_at_the_end(61));
    assert_eq!(tomorrow.periods, 2);
    assert!(tomorrow.gone.is_empty());
    assert!(
        (tomorrow.groups[0].average_pct - 10.0).abs() < 1e-9,
        "{tomorrow:?}"
    );
}

#[test]
fn the_choice_of_the_newest_day_begins_a_period_and_ends_none() {
    let rule = "rank_by = 'close'";
    // Until Friday, 1 March 2024, and a day longer.
    for (days, periods) in [(61, 1), (62, 2)] {
        let prices = market(15, days, &CostModel::none(), |n, _| n as f64 * 0.01);
        let record = judged(rule, &prices);
        assert_eq!(record.periods, periods, "{days} days");
        assert!(record.gone.is_empty(), "{days} days: {:?}", record.gone);
    }
}

#[test]
fn a_symbol_is_gone_only_after_some_days_without_it() {
    let choices = fixed(15, &[FIRST, FIRST + 30, FIRST + 59]);
    let best = id(&name(14));
    let without = |days: i64| {
        let mut prices = market(15, days, &CostModel::none(), |_, _| 0.0);
        prices.get_mut(&best).unwrap().bars.truncate(58);
        rank_record(&choices, &[], 0, &prices, Currency::USD)
    };
    // It can still come back, so the period waits for it.
    let soon = without(61);
    assert_eq!((soon.periods, soon.gone.len()), (1, 0));
    let later = without(70);
    assert_eq!(later.periods, 2);
    assert_eq!(later.gone.iter().collect::<Vec<_>>(), [&best]);
}

#[test]
fn a_coin_that_trades_on_saturday_does_not_end_the_period_of_the_shares() {
    let weekday = |day: i64| (day - FIRST) % 7 < 5;
    // The last choice is on Friday, 1 March 2024. The coin has prices until `last`, counted from the first day.
    let record = |last: i64| {
        let mut prices = market(15, last + 1, &CostModel::none(), |n, _| n as f64 * 0.01);
        for share in prices.values_mut() {
            share
                .bars
                .retain(|bar| weekday(bar.open_ts_ns.div_euclid(DAY_NS)));
        }
        let coin = (FIRST..=FIRST + last).map(|day| bar("BTC-USD", day, 100.0));
        prices.insert(id("BTC-USD"), share(coin.collect(), CostModel::none()));
        judged("rank_by = 'close'", &prices)
    };
    for day in [60, 61, 62] {
        let found = record(day);
        assert_eq!(found.periods, 1, "day {day}");
        assert!(found.gone.is_empty(), "day {day}: {:?}", found.gone);
    }
    // Monday.
    let found = record(63);
    assert_eq!((found.periods, found.gone.len()), (2, 0));
}
