//! `run --once` against a `run` that stayed on, with the same recorded prices.

use super::*;
use stockwise_engine::TomlStrategySpec;

#[path = "run_copy_tests.rs"]
mod copies;

type Build = fn() -> Box<dyn Strategy>;

/// Weekday sessions without two holidays: a Thursday, and a Monday after a weekend.
fn days_with_holidays(count: i64) -> Vec<Bar> {
    let mut bars = us_days(count);
    for holiday in ["2026-03-19", "2026-03-30"] {
        let before = bars.len();
        bars.retain(|b| bar_time(SegmentKind::Bars1d, b.open_ts_ns) != holiday);
        assert_eq!(bars.len(), before - 1, "{holiday} is no trading day");
    }
    bars
}

#[path = "run_rename_tests.rs"]
mod renames;

/// The same days with a second share.
fn with_second(days: &[Bar]) -> Vec<Bar> {
    let opens = days.iter().map(|b| b.open_ts_ns);
    let second = walk("MSFT", 21, opens, 13 * HOUR_NS / 2);
    days.iter().cloned().chain(second).collect()
}

fn from_file(text: &str, symbols: &[&str]) -> Box<dyn Strategy> {
    let spec: TomlStrategySpec = toml::from_str(text).unwrap();
    let ids: Vec<_> = symbols.iter().map(|s| inst(s)).collect();
    spec.with_symbols(&ids).build().unwrap()
}

fn sized() -> Box<dyn Strategy> {
    from_file(
        "name='sized'\nkind='rules'\nsize='15%'\nentry=['close > open']\nexit=['close < open']",
        &[AAPL, "MSFT"],
    )
}

/// Buys after each rise and holds until the stop, whose level depends on every close since the entry.
fn stopped() -> Box<dyn Strategy> {
    from_file(
        "name='stopped'\nkind='rules'\norder_qty='3'\nentry=['close > open']\nexit=['close < 1']\ntrailing_stop_pct='1'",
        &[AAPL],
    )
}

fn after_three_bars() -> Box<dyn Strategy> {
    from_file(
        "name='three'\nkind='rules'\norder_qty='2'\nentry=['close > open']\nexit=['close < 1']\nexit_after_bars=3",
        &[AAPL],
    )
}

/// In and out of each share with its average, so that it has sells and the buys that they pay for.
const WEEKLY: &str = "name='weekly'\nkind='rebalance'\nevery='week'\nmin_trade='0.1%'\n\
                      hold_if=['close > sma(4)']\n[weights]\nAAPL='15%'\nMSFT='15%'\n";

fn weekly() -> Box<dyn Strategy> {
    from_file(WEEKLY, &[AAPL, "MSFT"])
}

/// One start of `run --once` at `at_ns`, as the command makes it.
async fn start(
    session: &mut Session1,
    db: &Db,
    build: Build,
    at_ns: i64,
) -> (Result<()>, Vec<String>) {
    session.once = true;
    (session.loading_ns, session.decided) = (0, BTreeMap::new());
    session.current = false;
    let far = at_ns + 5 * HOUR_NS;
    let (mut ended, mut said) = session.try_run(db, build(), at_ns, far).await;
    let mut from = at_ns;
    // The prices are loaded again after a split.
    while said.last().is_some_and(|s| s.starts_with("split ")) {
        from = go_on(session, &said, from);
        let (again, more) = session.try_run(db, build(), from, far).await;
        ended = again;
        said.extend(more);
    }
    let ended = ended.map(|_| ());
    (ended, said)
}

/// Starts that are all to succeed.
async fn starts(session: &mut Session1, db: &Db, build: Build, at: &[i64]) -> Vec<String> {
    let mut all = Vec::new();
    for at_ns in at {
        let (ended, said) = start(session, db, build, *at_ns).await;
        ended.unwrap_or_else(|e| panic!("{e:#}: {said:#?}"));
        all.extend(said);
    }
    all
}

/// One start between each close from day 5 on and the next open: soon after it, late in the evening or
/// just before the open.
fn every_evening(days: &[Bar]) -> Vec<i64> {
    let nights = days.windows(2).enumerate().skip(5);
    nights
        .map(|(n, night)| match n % 3 {
            0 => night[0].close_ts_ns + 10 * MINUTE_NS,
            1 => night[0].close_ts_ns + 6 * HOUR_NS,
            _ => night[1].open_ts_ns - 20 * MINUTE_NS,
        })
        .collect()
}

fn session(bars: &[Bar], basket: bool) -> Session1 {
    let mut session = Session1::daily(bars);
    session.basket = basket;
    session
}

fn kept_file(db: &Db) -> PathBuf {
    let mut files = std::fs::read_dir(db.0.join("run-days")).unwrap();
    let path = files.find_map(|f| {
        let path = f.unwrap().path();
        path.extension()
            .is_some_and(|e| e == "json")
            .then_some(path)
    });
    path.unwrap()
}

fn kept(db: &Db) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(kept_file(db)).unwrap()).unwrap()
}

/// As if the last start had stopped after its first order: its end is not noted.
fn interrupt(db: &Db, before: &serde_json::Value) {
    std::fs::write(kept_file(db), before.to_string()).unwrap();
}

fn count(said: &[String], text: &str) -> usize {
    said.iter().filter(|s| s.contains(text)).count()
}

#[path = "run_once_partly_tests.rs"]
mod partly;

/// The trades of a `run` that stayed on from just before the close of day 5.
async fn stayed_on(tag: &str, on: &mut Session1, build: Build, from: i64, to: i64) -> Vec<Trade> {
    // It looks at prices less often than a real one. The first is still the open.
    on.poll_secs = Some(601);
    let db = Db::new(&format!("stayed-{tag}"));
    let said = on.run(&db, build(), from, to).await;
    if said.last().is_some_and(|s| s.starts_with("split ")) {
        let ended = go_on(on, &said, from);
        on.run(&db, build(), ended, to).await;
    }
    trades(&db.fills(), &on.bars)
}

/// Over two weekends, a Thursday and a Monday without trading.
async fn one_start_a_day_equals_staying_on(tag: &str, build: Build, two: bool) {
    let days = days_with_holidays(38);
    let bars = if two {
        with_second(&days)
    } else {
        days.clone()
    };
    let last = days.len() - 1;
    let mut on = session(&bars, tag == "weekly");
    let from = days[5].close_ts_ns - MINUTE_NS;
    let want = stayed_on(tag, &mut on, build, from, after(&days, last)).await;
    assert!(want.len() > if tag == "sma" { 1 } else { 5 }, "{want:?}");

    let db = Db::new(&format!("once-{tag}"));
    let mut once = session(&bars, tag == "weekly");
    let mut at = every_evening(&days);
    at.push(after(&days, last));
    let said = starts(&mut once, &db, build, &at).await;
    assert_eq!(trades(&db.fills(), &bars), want, "{said:#?}");
    // The fills have the time of the open, not that of the start that found them.
    let opens: BTreeSet<_> = bars.iter().map(|b| b.open_ts_ns).collect();
    assert!(db.fills().iter().all(|f| opens.contains(&f.ts_ns)));
    assert_eq!(count(&said, "missed"), 0, "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn one_start_a_day_trades_a_built_in_strategy_like_a_run_that_stayed_on() {
    one_start_a_day_equals_staying_on("sma", sma, false).await;
}

#[tokio::test(start_paused = true)]
async fn one_start_a_day_moves_a_trailing_stop_like_a_run_that_stayed_on() {
    one_start_a_day_equals_staying_on("stopped", stopped, false).await;
}

/// A stop and a target from the price paid, and a wait after each sale.
fn fixed_exits() -> Box<dyn Strategy> {
    let text = "name='fixed'\nkind='rules'\norder_qty='3'\nentry=['close > open']\nexit=['close < 1']\n\
                stop_loss_pct='1'\ntake_profit_pct='1'\nwait_after_exit=2";
    stockwise_engine::parse_toml_strategy(text).unwrap()
}

#[tokio::test(start_paused = true)]
async fn one_start_a_day_knows_the_price_paid_and_the_last_sale_like_a_run_that_stayed_on() {
    one_start_a_day_equals_staying_on("fixed", fixed_exits, false).await;
}

#[tokio::test(start_paused = true)]
async fn one_start_a_day_counts_the_bars_held_like_a_run_that_stayed_on() {
    one_start_a_day_equals_staying_on("three", after_three_bars, false).await;
}

#[tokio::test(start_paused = true)]
async fn one_start_a_day_sizes_its_buys_like_a_run_that_stayed_on() {
    one_start_a_day_equals_staying_on("sized", sized, true).await;
}

#[tokio::test(start_paused = true)]
async fn one_start_a_day_rebalances_like_a_run_that_stayed_on() {
    one_start_a_day_equals_staying_on("weekly", weekly, true).await;
}

/// On a holiday there is nothing new, and the evening after it is no substitute for a new day.
#[tokio::test(start_paused = true)]
async fn a_start_on_a_holiday_or_a_weekend_does_nothing_new() {
    let days = days_with_holidays(25);
    let holiday = at("2026-03-19T21:00:00Z");
    let n = days.iter().rposition(|b| b.close_ts_ns < holiday).unwrap();
    let db = Db::new("holiday");
    let mut once = session(&days, false);
    let evenings: Vec<_> = (5..=n).map(|n| after(&days, n)).collect();
    starts(&mut once, &db, sma, &evenings).await;
    let orders = || (db.open().open_orders().unwrap(), db.fills());
    let before = orders();
    // In the day, in the evening, and the next morning before the open.
    let again = [
        holiday - 4 * HOUR_NS,
        holiday,
        days[n + 1].open_ts_ns - HOUR_NS,
    ];
    let said = starts(&mut once, &db, sma, &again).await;
    assert_eq!(count(&said, "nothing to decide"), 3, "{said:#?}");
    assert_eq!(orders(), before);
}

/// Nobody started it on Friday. On a Monday without trading that day can still be decided on.
#[tokio::test(start_paused = true)]
async fn the_day_before_a_holiday_can_be_decided_on_until_the_market_opens() {
    let days = days_with_holidays(30);
    let evening = at("2026-03-30T21:00:00Z");
    let n = days.iter().rposition(|b| b.close_ts_ns < evening).unwrap();
    let db = Db::new("before-holiday");
    let mut once = session(&days, false);
    let mut at: Vec<_> = (5..n).map(|n| after(&days, n)).collect();
    // While it is not clear whether the market opens that Monday, nothing is placed or given up.
    let noon = evening - 4 * HOUR_NS;
    at.push(noon);
    let said = starts(&mut once, &db, always_in_and_out, &at).await;
    assert!(count(&said, "is not clear") > 0, "{said:#?}");
    let placed = db.open().open_orders().unwrap();
    assert!(placed.is_empty(), "{placed:?}");
    let said = starts(&mut once, &db, always_in_and_out, &[evening]).await;
    assert_eq!(db.open().open_orders().unwrap().len(), 1, "{said:#?}");
    assert_eq!(count(&said, "missed"), 0, "{said:#?}");
}

/// Buys when it holds nothing and sells when it holds something, on every bar.
fn always_in_and_out() -> Box<dyn Strategy> {
    from_file(
        "name='each'\nkind='rules'\norder_qty='1'\nentry=['close > 0']\nexit=['close > 100000']\nexit_after_bars=1",
        &[AAPL],
    )
}

#[tokio::test(start_paused = true)]
async fn the_second_start_of_an_evening_does_nothing() {
    let days = us_days(12);
    let db = Db::new("twice");
    let mut once = session(&days, false);
    let first = after(&days, 6);
    let said = starts(&mut once, &db, always_in_and_out, &[first]).await;
    assert_eq!(count(&said, "BUY 1 at market, waits"), 1, "{said:#?}");
    let orders = db.open().open_orders().unwrap();
    assert_eq!(orders.len(), 1);
    let said = starts(&mut once, &db, always_in_and_out, &[first + HOUR_NS]).await;
    assert_eq!(count(&said, "nothing to decide"), 1, "{said:#?}");
    assert_eq!(count(&said, " close "), 0, "{said:#?}");
    assert_eq!(db.open().open_orders().unwrap(), orders);
}

/// The next start comes days later. The order still gets the price of its own open, and the days in
/// between are named, now and later.
#[tokio::test(start_paused = true)]
async fn a_late_start_fills_at_the_open_and_names_the_days_it_missed() {
    let days = us_days(16);
    let db = Db::new("late");
    let mut once = session(&days, false);
    let said = starts(
        &mut once,
        &db,
        always_in_and_out,
        &[after(&days, 6), after(&days, 9)],
    )
    .await;
    let fills = db.fills();
    assert_eq!(fills.len(), 1, "{said:#?}");
    assert_eq!(fills[0].ts_ns, days[7].open_ts_ns);
    let first = paid(Side::Buy, 1, days[7].open, &days[..7]);
    assert_eq!(Some(fills[0].fill_price), first);
    let day = |n: usize| bar_time(SegmentKind::Bars1d, days[n].open_ts_ns);
    for n in [7, 8] {
        let line = format!("missed {} for AUTO:AAPL", day(n));
        assert_eq!(count(&said, &line), 1, "{line}: {said:#?}");
        assert_eq!(count(&said, &format!("{} AUTO:AAPL close", day(n))), 1);
    }
    // Day 9 is decided on: the holding is sold.
    assert_eq!(count(&said, "SELL 1 at market, waits"), 1, "{said:#?}");
    let said = starts(&mut once, &db, always_in_and_out, &[after(&days, 10)]).await;
    let list = format!("{}, {}", day(7), day(8));
    assert_eq!(count(&said, &list), 1, "{list}: {said:#?}");
}

/// The computer of the other one slept through the same evenings.
async fn missed_days_equal_a_sleep(tag: &str, build: Build, two: bool) {
    let days = days_with_holidays(38);
    let bars = if two {
        with_second(&days)
    } else {
        days.clone()
    };
    // A week's rebalance is among them.
    let (gone, back, last) = (13, 17, days.len() - 1);
    let mut on = session(&bars, tag == "weekly");
    let from = days[5].close_ts_ns - MINUTE_NS;
    let asleep = days[gone].close_ts_ns + HOUR_NS;
    let slept_ns = days[back].close_ts_ns + HOUR_NS - asleep;
    on.sleep = Some((asleep - from, slept_ns));
    let to = after(&days, last) - slept_ns;
    let want = stayed_on(&format!("slept-{tag}"), &mut on, build, from, to).await;
    assert!(want.len() > 5, "{want:?}");

    let db = Db::new(&format!("skipped-{tag}"));
    let mut once = session(&bars, tag == "weekly");
    let evenings = (5..=last).filter(|n| *n <= gone || *n >= back);
    let at: Vec<_> = evenings.map(|n| after(&days, n)).collect();
    let said = starts(&mut once, &db, build, &at).await;
    assert_eq!(trades(&db.fills(), &bars), want, "{said:#?}");
    let missed = (back - gone - 1) * if two { 2 } else { 1 };
    assert_eq!(count(&said, "warning: missed "), missed, "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn missed_days_leave_a_trailing_stop_as_a_sleep_leaves_that_of_a_run() {
    missed_days_equal_a_sleep("stopped", stopped, false).await;
}

#[tokio::test(start_paused = true)]
async fn missed_days_leave_a_basket_as_a_sleep_leaves_that_of_a_run() {
    missed_days_equal_a_sleep("weekly", weekly, true).await;
}

#[tokio::test(start_paused = true)]
async fn a_start_after_the_next_open_places_nothing() {
    let days = us_days(16);
    let db = Db::new("too-late");
    let mut once = session(&days, false);
    let noon = days[7].open_ts_ns + 2 * HOUR_NS;
    // Also the very first start.
    let said = starts(&mut once, &db, always_in_and_out, &[noon]).await;
    let missed = bar_time(SegmentKind::Bars1d, days[6].open_ts_ns);
    assert_eq!(
        count(&said, &format!("missed {missed} for")),
        1,
        "{said:#?}"
    );
    assert!(db.open().open_orders().unwrap().is_empty());
    // The day that was running then is not lost.
    starts(&mut once, &db, always_in_and_out, &[after(&days, 7)]).await;
    assert_eq!(db.open().open_orders().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_basket_that_missed_its_day_is_named_with_what_happens_next() {
    let days = days_with_holidays(40);
    let bars = with_second(&days);
    let monday = at("2026-03-23T21:00:00Z");
    let n = days
        .iter()
        .position(|b| b.close_ts_ns > monday - 5 * HOUR_NS)
        .unwrap();
    let db = Db::new("missed-week");
    let mut once = session(&bars, true);
    let before: Vec<_> = (5..n).map(|n| after(&days, n)).collect();
    starts(&mut once, &db, weekly, &before).await;
    // Too late for Monday: the market is open on Tuesday.
    let tuesday = days[n + 1].open_ts_ns + HOUR_NS;
    let said = starts(&mut once, &db, weekly, &[tuesday]).await;
    let named = "the basket was to be rebalanced on 2026-03-23, which was missed";
    let next = "makes up for it on the next day that it decides on in time";
    assert_eq!(count(&said, named), 1, "{said:#?}");
    assert_eq!(count(&said, next), 1, "{said:#?}");
    let said = starts(&mut once, &db, weekly, &[after(&days, n + 1)]).await;
    assert_eq!(count(&said, named), 1, "{said:#?}");
    assert_eq!(count(&said, "made up for now"), 1, "{said:#?}");
    // And that is the end of it.
    let said = starts(&mut once, &db, weekly, &[after(&days, n + 2)]).await;
    assert_eq!(count(&said, named), 0, "{said:#?}");
}

/// The weights in the file are halved in the middle of the year.
#[tokio::test(start_paused = true)]
async fn a_basket_with_new_settings_is_brought_to_its_new_weights() {
    const FIXED: &str = "name='fixed'\nkind='rebalance'\nevery='year'\n[weights]\n";
    let whole: Build = || from_file(&format!("{FIXED}AAPL='12%'\nMSFT='12%'"), &[AAPL, "MSFT"]);
    let halved: Build = || from_file(&format!("{FIXED}AAPL='6%'\nMSFT='6%'"), &[AAPL, "MSFT"]);
    let days = us_days(16);
    let bars = with_second(&days);
    let db = Db::new("new-settings");
    let mut once = session(&bars, true);
    starts(&mut once, &db, whole, &[after(&days, 6), after(&days, 7)]).await;
    assert_eq!(db.fills().len(), 2);
    assert!(db.open().open_orders().unwrap().is_empty());
    once.label = "other";
    let said = starts(&mut once, &db, halved, &[after(&days, 8)]).await;
    assert_eq!(count(&said, "because its settings changed"), 1, "{said:#?}");
    let sells = db.open().open_orders().unwrap();
    assert_eq!(sells.len(), 2, "{said:#?}");
    assert!(sells.iter().all(|o| o.side == Side::Sell));
}

#[tokio::test(start_paused = true)]
async fn a_close_that_does_not_come_is_an_error_and_can_be_tried_again() {
    let days = us_days(16);
    let db = Db::new("no-close");
    let mut once = session(&days, false);
    // The venue has quotes of that day, and its bar three hours later.
    once.late = Some((days[6].open_ts_ns, 3 * HOUR_NS));
    let (ended, said) = start(&mut once, &db, always_in_and_out, after(&days, 6)).await;
    let why = format!("{:#}", ended.unwrap_err());
    assert!(
        why.contains("no closing price of AUTO:AAPL"),
        "{why}: {said:#?}"
    );
    assert!(db.open().open_orders().unwrap().is_empty());
    let later = days[6].close_ts_ns + 4 * HOUR_NS;
    let said = starts(&mut once, &db, always_in_and_out, &[later]).await;
    assert_eq!(count(&said, "missed"), 0, "{said:#?}");
    assert_eq!(db.open().open_orders().unwrap().len(), 1);
}

/// The first start of all fails like that. The day before is nothing that it missed.
#[tokio::test(start_paused = true)]
async fn a_first_start_without_a_close_has_missed_nothing() {
    let days = us_days(16);
    let db = Db::new("first-no-close");
    let mut once = session(&days, false);
    once.late = Some((days[6].open_ts_ns, 3 * HOUR_NS));
    let (ended, said) = start(&mut once, &db, always_in_and_out, after(&days, 6)).await;
    assert!(ended.is_err());
    assert_eq!(count(&said, "missed"), 0, "{said:#?}");
    let later = days[6].close_ts_ns + 4 * HOUR_NS;
    let said = starts(&mut once, &db, always_in_and_out, &[later]).await;
    assert_eq!(
        count(&said, "missed") + count(&said, "not traded so far"),
        0,
        "{said:#?}"
    );
    assert_eq!(db.open().open_orders().unwrap().len(), 1);
}

/// A close that is some minutes late is waited for.
#[tokio::test(start_paused = true)]
async fn a_late_close_is_waited_for() {
    let days = us_days(16);
    let db = Db::new("late-close");
    let mut once = session(&days, false);
    once.late = Some((days[6].open_ts_ns, 40 * MINUTE_NS));
    let said = starts(
        &mut once,
        &db,
        always_in_and_out,
        &[days[6].close_ts_ns + 1],
    )
    .await;
    assert_eq!(db.open().open_orders().unwrap().len(), 1, "{said:#?}");
}

/// A `run` that was on at the close has decided on the day.
#[tokio::test(start_paused = true)]
async fn a_day_that_run_decided_on_is_not_decided_on_again() {
    let days = us_days(16);
    let db = Db::new("after-run");
    let mut on = session(&days, false);
    on.keeps_days = true;
    let (from, to) = (after(&days, 5), after(&days, 6));
    on.run(&db, always_in_and_out(), from, to).await;
    let orders = db.open().open_orders().unwrap();
    assert_eq!(orders.len(), 1);
    let mut once = session(&days, false);
    let said = starts(&mut once, &db, always_in_and_out, &[to + HOUR_NS]).await;
    assert_eq!(count(&said, "nothing to decide"), 1, "{said:#?}");
    assert_eq!(db.open().open_orders().unwrap(), orders);
}

#[test]
fn only_one_start_works_on_a_share_at_a_time() {
    let db = Db::new("claims");
    let (aapl, msft) = ([inst(AAPL)], [inst("NASDAQ:AAPL"), inst("MSFT")]);
    let claim = |strategy, ids: &[InstrumentId]| Days::claim(&db.0, strategy, ids).unwrap();
    let watch = |strategy, ids: &[InstrumentId]| Days::watch(&db.0, strategy, ids).unwrap();
    let first = claim("sma", &aapl);
    assert!(first.is_some());
    assert!(claim("sma", &aapl).is_none());
    // Nobody would decide on the other share, so that is not the same as having nothing to do.
    let Err(e) = Days::claim(&db.0, "sma", &msft) else {
        panic!("one of two is taken")
    };
    let why = format!("{e:#}");
    assert!(
        why.contains("on NASDAQ:AAPL") && !why.contains("MSFT"),
        "{why}"
    );
    // And it holds nothing itself.
    assert!(claim("sma", &[inst("MSFT")]).is_some());
    assert!(watch("sma", &aapl).is_none());
    // Another strategy, and another share.
    assert!(claim("Sma", &aapl).is_some());
    assert!(claim("sma", &[inst("MSFT")]).is_some());
    drop(first);
    // Two of `run` were always allowed next to each other.
    let on = (watch("sma", &aapl), watch("sma", &msft));
    assert!(on.0.is_some() && on.1.is_some());
    assert!(claim("sma", &aapl).is_none());
    drop(on);
    assert!(claim("sma", &msft).is_some());
}

/// The power failed after the order was placed and before the end was noted.
#[tokio::test(start_paused = true)]
async fn an_interrupted_start_is_not_repeated_once_it_placed_an_order() {
    let days = us_days(16);
    for placed in [true, false] {
        let db = Db::new(&format!("interrupted-{placed}"));
        let mut once = session(&days, false);
        starts(&mut once, &db, always_in_and_out, &[after(&days, 5)]).await;
        let before = kept(&db);
        starts(&mut once, &db, always_in_and_out, &[after(&days, 6)]).await;
        let orders = db.open().open_orders().unwrap();
        assert_eq!(orders.len(), 1);
        interrupt(&db, &before);
        if !placed {
            // It stopped even before that.
            let sql = rusqlite::Connection::open(db.0.join("paper.db")).unwrap();
            sql.execute(
                "DELETE FROM orders WHERE status IN ('open', 'accepted')",
                [],
            )
            .unwrap();
        }
        let again = after(&days, 6) + HOUR_NS;
        let said = starts(&mut once, &db, always_in_and_out, &[again]).await;
        assert_eq!(db.open().open_orders().unwrap().len(), 1, "{said:#?}");
        assert_eq!(
            count(&said, "was interrupted"),
            usize::from(placed),
            "{said:#?}"
        );
        assert_eq!(count(&said, " close "), usize::from(!placed), "{said:#?}");
    }
}

async fn a_split_equals_staying_on(tag: &str, build: Build, two: bool) {
    let days = us_days(32);
    let bars = if two {
        with_second(&days)
    } else {
        days.clone()
    };
    let split = Split {
        instrument: inst(AAPL),
        ex_ns: days[12].open_ts_ns,
        ratio: SplitRatio::try_new(dec!(5), dec!(1)),
    };
    let last = days.len() - 1;
    let mut on = session(&bars, tag == "weekly");
    on.split = Some(split.clone());
    let from = days[5].close_ts_ns - MINUTE_NS;
    let tag = format!("split-{tag}");
    let want = stayed_on(&tag, &mut on, build, from, after(&days, last)).await;
    assert!(want.len() > 5, "{want:?}");

    let db = Db::new(&format!("once-{tag}"));
    let mut once = session(&bars, tag == "split-weekly");
    once.split = Some(split);
    let at: Vec<_> = (5..=last).map(|n| after(&days, n)).collect();
    let said = starts(&mut once, &db, build, &at).await;
    assert_eq!(count(&said, "starts again on the prices"), 1, "{said:#?}");
    let again = "the basket is brought to its target weights again, because a share that it trades";
    assert_eq!(
        count(&said, again),
        usize::from(tag == "split-weekly"),
        "{said:#?}"
    );
    assert_eq!(trades(&db.fills(), &bars), want, "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn a_split_between_two_starts_keeps_a_trailing_stop() {
    a_split_equals_staying_on("stopped", stopped, false).await;
}

#[tokio::test(start_paused = true)]
async fn a_split_between_two_starts_rebalances_a_basket_as_in_a_run() {
    a_split_equals_staying_on("weekly", weekly, true).await;
}

/// The network is gone again right after the start, so the hours of the exchange are not known at first.
#[tokio::test(start_paused = true)]
async fn a_start_that_does_not_know_the_trading_hours_asks_again() {
    let days = us_days(16);
    for (minutes, comes) in [(20, true), (200, false)] {
        let db = Db::new(&format!("no-hours-{minutes}"));
        let mut once = session(&days, false);
        let at = after(&days, 6);
        once.down = Some((at, at + minutes * MINUTE_NS));
        let (ended, said) = start(&mut once, &db, always_in_and_out, at).await;
        assert_eq!(ended.is_ok(), comes, "{said:#?}");
        let orders = db.open().open_orders().unwrap().len();
        assert_eq!(orders, usize::from(comes), "{said:#?}");
        assert_eq!(count(&said, "nothing to decide"), 0, "{said:#?}");
    }
}

/// The docs say to remove the account to start again.
#[tokio::test(start_paused = true)]
async fn a_new_account_begins_anew() {
    const FIXED: &str = "name='fixed'\nkind='rebalance'\nevery='year'\n[weights]\n";
    let build: Build = || from_file(&format!("{FIXED}AAPL='12%'\nMSFT='12%'"), &[AAPL, "MSFT"]);
    let days = us_days(16);
    // Removed while the first orders wait, and after they filled. Started again in the same evening, and
    // in the next one.
    for (tag, last, next) in [
        ("waits", 6, 6),
        ("waits-next", 6, 7),
        ("filled", 7, 7),
        ("filled-next", 7, 8),
    ] {
        let db = Db::new(&format!("new-account-{tag}"));
        let mut once = session(&with_second(&days), true);
        let at: Vec<_> = (6..=last).map(|n| after(&days, n)).collect();
        starts(&mut once, &db, build, &at).await;
        for file in ["paper.db", "paper.db-wal", "paper.db-shm"] {
            let _ = std::fs::remove_file(db.0.join(file));
        }
        let at = after(&days, next) + HOUR_NS;
        let said = starts(&mut once, &db, build, &[at]).await;
        let orders = db.open().open_orders().unwrap();
        assert_eq!(orders.len(), 2, "{tag}: {said:#?}");
        assert_eq!(count(&said, "another paper account"), 1, "{tag}: {said:#?}");
    }
}

/// A quarter of an hour before the open the close of the other share is still not there.
#[tokio::test(start_paused = true)]
async fn a_share_does_not_miss_its_open_for_a_close_that_is_late() {
    let days = us_days(16);
    let db = Db::new("one-late");
    let mut once = session(&with_second(&days), false);
    let day = days[6].open_ts_ns;
    once.daily
        .retain(|b| b.instrument == inst(AAPL) || b.open_ts_ns != day);
    let at = days[7].open_ts_ns - 15 * MINUTE_NS;
    let (ended, said) = start(&mut once, &db, sized, at).await;
    let why = format!("{:#}", ended.unwrap_err());
    assert!(why.contains("MSFT") && !why.contains("AAPL"), "{why}");
    assert_eq!(count(&said, "AUTO:AAPL close"), 1, "{said:#?}");
    assert_eq!(count(&said, "missed"), 0, "{said:#?}");
    assert_eq!(count(&said, "not sent"), 0, "{said:#?}");
}

/// The rules look at another share, whose close does not come. After an hour they decide without it,
/// as in a `run` that stays on.
#[tokio::test(start_paused = true)]
async fn a_late_close_of_a_share_looked_at_is_no_failure() {
    let days = us_days(16);
    let looks: Build = || {
        let text = "name='looks'\nkind='rules'\norder_qty='1'\nentry=['close of MSFT > 0']\nexit=['close < 1']";
        let spec: TomlStrategySpec = toml::from_str(text).unwrap();
        spec.with_symbols(&[inst(AAPL)])
            .with_references(Vec::new())
            .build()
            .unwrap()
    };
    let db = Db::new("late-look");
    let mut once = session(&days, false);
    let opens = days.iter().map(|b| b.open_ts_ns + MINUTE_NS);
    once.references = walk("MSFT", 6, opens, 13 * HOUR_NS / 2);
    once.late = Some((once.references[6].open_ts_ns, 9 * HOUR_NS));
    let at = after(&days, 6);
    let said = starts(&mut once, &db, looks, &[at]).await;
    assert_eq!(db.open().open_orders().unwrap().len(), 1, "{said:#?}");
    // The day is done, so a second start does not wait for that close either.
    let said = starts(&mut once, &db, looks, &[at + 2 * HOUR_NS]).await;
    assert_eq!(count(&said, "waiting up to an hour"), 0, "{said:#?}");
}

/// That share had a holiday, so the decision waits for an hour. The computer goes off meanwhile.
#[tokio::test(start_paused = true)]
async fn a_start_that_ends_while_it_waits_forgets_no_order() {
    let days = us_days(16);
    let looks: Build = || {
        let text = "name='looks'\nkind='rebalance'\nevery='week'\nhold_if=['close of NVDA > 0']\n\
                    [weights]\nAAPL='12%'\nMSFT='12%'\n";
        let spec: TomlStrategySpec = toml::from_str(text).unwrap();
        let ids = [inst(AAPL), inst("MSFT")];
        spec.with_symbols(&ids)
            .with_references(Vec::new())
            .build()
            .unwrap()
    };
    let db = Db::new("off-while-waiting");
    let mut once = session(&with_second(&days), true);
    let opens = days.iter().map(|b| b.open_ts_ns);
    once.references = walk("NVDA", 6, opens, 13 * HOUR_NS / 2);
    once.references.remove(7);
    starts(&mut once, &db, looks, &[after(&days, 6)]).await;
    let orders = |db: &Db| kept(db)["strategies"]["AUTO:AAPL,AUTO:MSFT"]["orders"].clone();
    let before = orders(&db);
    assert_eq!(before.as_object().unwrap().len(), 2, "{before}");
    let at = after(&days, 7);
    let (_, said) = once.try_run(&db, looks(), at, at + 10 * MINUTE_NS).await;
    assert_eq!(count(&said, " close "), 0, "{said:#?}");
    assert_eq!(db.fills().len(), 2);
    assert_eq!(orders(&db), before);
}

/// Sydney opens on the evening before in UTC.
#[tokio::test(start_paused = true)]
async fn a_missed_day_has_the_date_of_its_exchange() {
    let opens = (0..12).filter(|d| d % 7 < 5);
    let opens = opens.map(|d| at("2026-03-01T23:00:00Z") + d * DAY_NS);
    let days = walk("BHP.AX", 6, opens, 6 * HOUR_NS);
    let build: Build = || {
        let text =
            "name='each'\nkind='rules'\norder_qty='1'\nentry=['close > 0']\nexit=['close < 1']";
        from_file(text, &["BHP.AX"])
    };
    let db = Db::new("sydney");
    let mut once = session(&days, false);
    // Monday 9 March 2026 is over.
    let said = starts(&mut once, &db, build, &[days[6].open_ts_ns + HOUR_NS]).await;
    assert_eq!(count(&said, "missed 2026-03-09 for"), 1, "{said:#?}");
    assert_eq!(
        kept(&db)["shares"]["AUTO:BHP.AX"]["missed"][0],
        "2026-03-09"
    );
}

/// The power failed while it traded two shares. The next start names only one of them.
#[tokio::test(start_paused = true)]
async fn an_interrupted_day_is_over_for_each_of_its_shares() {
    let days = us_days(16);
    let both: Build = || {
        let text =
            "name='each'\nkind='rules'\norder_qty='1'\nentry=['close > 0']\nexit=['close < 1']";
        from_file(text, &[AAPL, "MSFT"])
    };
    let db = Db::new("interrupted-two");
    let mut once = session(&with_second(&days), false);
    starts(&mut once, &db, both, &[after(&days, 5)]).await;
    let sql = rusqlite::Connection::open(db.0.join("paper.db")).unwrap();
    sql.execute("DELETE FROM orders", []).unwrap();
    let before = serde_json::json!({ "strategies": { "AUTO:AAPL,AUTO:MSFT": {} } });
    std::fs::write(kept_file(&db), before.to_string()).unwrap();
    starts(&mut once, &db, both, &[after(&days, 6)]).await;
    let orders = db.open().open_orders().unwrap();
    assert_eq!(orders.len(), 2);
    interrupt(&db, &before);
    let mut one = session(&days, false);
    let said = starts(&mut one, &db, both, &[after(&days, 6) + HOUR_NS]).await;
    assert_eq!(count(&said, "was interrupted"), 1, "{said:#?}");
    assert_eq!(db.open().open_orders().unwrap(), orders, "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn a_basket_says_that_it_begins_again_after_an_interrupted_start() {
    let days = us_days(16);
    let db = Db::new("interrupted-basket");
    let mut once = session(&with_second(&days), true);
    starts(&mut once, &db, weekly, &[after(&days, 5)]).await;
    let before = kept(&db);
    let mut n = 6;
    // The first evening on which it trades again.
    while db.open().open_orders().unwrap().is_empty() || n == 6 {
        starts(&mut once, &db, weekly, &[after(&days, n)]).await;
        n += 1;
    }
    interrupt(&db, &before);
    let said = starts(&mut once, &db, weekly, &[after(&days, n)]).await;
    assert_eq!(
        count(&said, "because the last start was interrupted"),
        1,
        "{said:#?}"
    );
}

#[test]
fn the_order_and_the_names_of_the_symbols_are_no_settings() {
    let spec: TomlStrategySpec = toml::from_str(WEEKLY).unwrap();
    let label = |ids: &[&str]| {
        let ids: Vec<_> = ids.iter().map(|s| inst(s)).collect();
        super::once::label(&spec.clone().with_symbols(&ids), &ids)
    };
    assert_eq!(label(&["MSFT", "NASDAQ:AAPL"]), label(&[AAPL, "MSFT"]));
    assert_ne!(label(&[AAPL, "MSFT"]), label(&[AAPL, "NVDA"]));
}

/// The two best of three shares, chosen once a month. All of the money is in them, so the new one can
/// only be bought with what the sale of the old one brought.
fn best_two() -> Box<dyn Strategy> {
    from_file(
        "name='best'\nkind='rebalance'\nevery='month'\ntop=2\nrank_by='return(5)'\n",
        &[AAPL, "MSFT", "NVDA"],
    )
}

/// NVDA takes the place of AAPL at the end of March. Prices go on moving after that.
fn a_new_best_share(days: &[Bar]) -> Vec<Bar> {
    let path = |price: fn(i64) -> i64| -> Vec<_> {
        let each = (0..).take(days.len());
        each.map(|n| (price(n - 1), price(n))).collect()
    };
    let aapl = path(|n| {
        if n < 15 {
            100 + 2 * n
        } else {
            130 - 3 * (n - 15)
        }
    });
    let msft = path(|n| 100 + 3 * n);
    let nvda = path(|n| if n < 15 { 100 } else { 100 + 8 * (n - 15) });
    [(AAPL, aapl), ("MSFT", msft), ("NVDA", nvda)]
        .iter()
        .flat_map(|(symbol, prices)| priced(symbol, days, prices, 0))
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_monthly_basket_sells_one_evening_and_buys_the_next_and_only_once() {
    let days = us_days(33);
    let bars = a_new_best_share(&days);
    let april = days
        .iter()
        .position(|b| b.open_ts_ns > at("2026-04-01T00:00:00Z"));
    let april = april.unwrap();
    let mut session = session(&bars, true);
    let limits = RiskLimits {
        max_order_notional: dec!(100000),
        max_position_weight_pct: dec!(100),
        ..limits()
    };
    session.risk = Some(Arc::new(move || Ok(limits)));
    let db = Db::new("monthly");
    let mut orders = BTreeMap::new();
    for n in 6..days.len() {
        starts(&mut session, &db, best_two, &[after(&days, n)]).await;
        let placed = db.open().open_orders().unwrap();
        let placed: Vec<_> = placed
            .iter()
            .map(|o| (o.side, o.instrument.symbol().to_string()))
            .collect();
        if !placed.is_empty() {
            orders.insert(n, placed);
        }
    }
    let order = |side, symbol: &str| (side, symbol.to_string());
    let want = BTreeMap::from([
        (6, vec![order(Side::Buy, AAPL), order(Side::Buy, "MSFT")]),
        (april, vec![order(Side::Sell, AAPL)]),
        (april + 1, vec![order(Side::Buy, "NVDA")]),
    ]);
    let mut got = orders.clone();
    // What MSFT gained is sold in April as well.
    for (n, side) in [(april, Side::Sell), (april + 1, Side::Buy)] {
        if let Some(list) = got.get_mut(&n) {
            list.retain(|(s, symbol)| *s != side || symbol != "MSFT");
        }
    }
    assert_eq!(got, want, "{orders:#?}");

    let fills = db.fills();
    let of = |symbol: &str, side| -> Decimal {
        let own = fills
            .iter()
            .filter(|f| f.instrument == inst(symbol) && f.side == side);
        own.map(|f| f.notional(Decimal::ONE).unwrap()).sum()
    };
    let spare = dec!(100000) - of(AAPL, Side::Buy) - of("MSFT", Side::Buy);
    let bought = of("NVDA", Side::Buy);
    assert!(
        bought > dec!(3) * spare && bought > dec!(30000),
        "{bought} with {spare} to spare"
    );
    assert_eq!(
        fills
            .iter()
            .filter(|f| f.instrument == inst("NVDA"))
            .count(),
        1
    );
}

/// AAPL falls below its average in the middle of the quarter. Only the next quarter may sell it.
#[tokio::test(start_paused = true)]
async fn a_daily_start_does_not_judge_hold_if_again_inside_the_period() {
    let quarterly: Build = || {
        let text = "name='quarterly'\nkind='rebalance'\nevery='quarter'\nhold_if=['close > sma(3)']\n\
                    [weights]\nAAPL='15%'\nMSFT='15%'\n";
        from_file(text, &[AAPL, "MSFT"])
    };
    let days = us_days(28);
    let up = |n: i64| 100 + n;
    let path = |price: &dyn Fn(i64) -> i64| -> Vec<_> {
        let each = (0..).take(days.len());
        each.map(|n| (price(n), price(n))).collect()
    };
    let aapl = path(&|n| if n < 13 { up(n) } else { up(12) - (n - 12) });
    let mut bars = priced(AAPL, &days, &aapl, 0);
    bars.extend(priced("MSFT", &days, &path(&up), 0));
    let db = Db::new("quarterly");
    let mut once = session(&bars, true);
    let april = days
        .iter()
        .position(|b| b.open_ts_ns > at("2026-04-01T00:00:00Z"));
    let april = april.unwrap();
    let evenings =
        |from: usize, to: usize| -> Vec<_> { (from..to).map(|n| after(&days, n)).collect() };
    starts(&mut once, &db, quarterly, &evenings(9, april)).await;
    let sides = || -> Vec<_> { db.fills().iter().map(|f| f.side).collect() };
    assert_eq!(sides(), [Side::Buy, Side::Buy]);
    starts(&mut once, &db, quarterly, &evenings(april, april + 2)).await;
    let sold: Vec<_> = db
        .fills()
        .into_iter()
        .filter(|f| f.side == Side::Sell)
        .collect();
    assert!(sold.iter().any(|f| f.instrument == inst(AAPL)), "{sold:#?}");
}

/// The order of an interrupted start was cancelled by hand before the next one.
#[tokio::test(start_paused = true)]
async fn a_cancelled_order_of_an_interrupted_start_is_not_placed_again() {
    let days = us_days(16);
    let db = Db::new("interrupted-cancelled");
    let mut once = session(&days, false);
    starts(&mut once, &db, always_in_and_out, &[after(&days, 5)]).await;
    let before = kept(&db);
    starts(&mut once, &db, always_in_and_out, &[after(&days, 6)]).await;
    let order = db.open().open_orders().unwrap().remove(0);
    db.open().cancel_order(&order.client_order_id).unwrap();
    interrupt(&db, &before);
    let again = after(&days, 6) + HOUR_NS;
    let said = starts(&mut once, &db, always_in_and_out, &[again]).await;
    assert!(db.open().open_orders().unwrap().is_empty(), "{said:#?}");
}

/// Of two shares only the first was traded when the start ended. The other one is still to be decided.
#[tokio::test(start_paused = true)]
async fn an_interrupted_start_goes_on_with_the_shares_it_did_not_reach() {
    let days = us_days(16);
    let both: Build = || {
        let text =
            "name='each'\nkind='rules'\norder_qty='1'\nentry=['close > 0']\nexit=['close < 1']";
        from_file(text, &[AAPL, "MSFT"])
    };
    let db = Db::new("interrupted-between");
    let mut once = session(&with_second(&days), false);
    let at = after(&days, 6);
    starts(&mut once, &db, both, &[at]).await;
    interrupt(&db, &serde_json::json!({}));
    let sql = rusqlite::Connection::open(db.0.join("paper.db")).unwrap();
    let gone = sql.execute("DELETE FROM orders WHERE instrument LIKE '%MSFT%'", []);
    assert_eq!(gone.unwrap(), 1);
    let said = starts(&mut once, &db, both, &[at + HOUR_NS]).await;
    let orders = db.open().open_orders().unwrap();
    let mut symbols: Vec<_> = orders.iter().map(|o| o.instrument.symbol()).collect();
    symbols.sort();
    assert_eq!(symbols, [AAPL, "MSFT"], "{said:#?}");
}

/// `run` could not write its note, or stopped just before it.
#[tokio::test(start_paused = true)]
async fn a_day_that_run_traded_without_a_note_is_not_traded_again() {
    let days = us_days(16);
    let db = Db::new("run-without-note");
    let on = session(&days, false);
    let (from, to) = (after(&days, 5), after(&days, 6));
    on.run(&db, always_in_and_out(), from, to).await;
    let orders = db.open().open_orders().unwrap();
    assert_eq!(orders.len(), 1);
    let mut once = session(&days, false);
    let said = starts(&mut once, &db, always_in_and_out, &[to + HOUR_NS]).await;
    assert_eq!(db.open().open_orders().unwrap(), orders, "{said:#?}");
}

/// Fails on the first bar after the past ones, as when the program stops in the middle of it.
struct Stops(Box<dyn Strategy>, i64);

impl Strategy for Stops {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn on_event(
        &mut self,
        env: &stockwise_bus::EventEnvelope<MarketEvent>,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        assert!(env.payload.ts_ns() < self.1, "stopped in the middle");
        self.0.on_event(env, ctx)
    }
}

#[tokio::test(start_paused = true)]
async fn a_day_on_which_run_stopped_before_it_decided_is_still_open() {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::task::Poll;
    let days = us_days(16);
    let db = Db::new("run-stopped-in-between");
    let mut on = session(&days, false);
    on.keeps_days = true;
    let (from, to) = (after(&days, 5), after(&days, 6));
    let stops = Box::new(Stops(always_in_and_out(), days[6].close_ts_ns));
    let mut running = Box::pin(on.run(&db, stops, from, to));
    let stopped = std::future::poll_fn(|cx| {
        match catch_unwind(AssertUnwindSafe(|| running.as_mut().poll(cx))) {
            Ok(Poll::Pending) => Poll::Pending,
            ended => Poll::Ready(ended.is_err()),
        }
    });
    assert!(stopped.await);
    drop(running);
    let mut once = session(&days, false);
    let said = starts(&mut once, &db, always_in_and_out, &[to + HOUR_NS]).await;
    assert_eq!(db.open().open_orders().unwrap().len(), 1, "{said:#?}");
}

/// The answer to the last question for a price comes after the open.
#[tokio::test(start_paused = true)]
async fn a_start_that_asks_across_the_open_places_nothing() {
    let days = us_days(16);
    let db = Db::new("across-the-open");
    let mut once = session(&days, false);
    once.quotes_take = Some(Duration::from_secs(120));
    let at = days[7].open_ts_ns - MINUTE_NS;
    let (_, said) = start(&mut once, &db, always_in_and_out, at).await;
    let sent = count(&said, "waits for the next price");
    assert_eq!(sent, 0, "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn the_first_download_is_tried_again_while_the_network_fails() {
    let clock = TestClock::at(0, None);
    let failing = |times: usize, why: fn() -> anyhow::Error| {
        let asked = std::cell::Cell::new(0);
        async move || {
            asked.set(asked.get() + 1);
            if asked.get() > times {
                Ok(asked.get())
            } else {
                Err(why())
            }
        }
    };
    let offline = || anyhow::Error::from(VenueError::Timeout("slow".into())).context("no bars");
    let wrong = || anyhow::Error::from(VenueError::NotFound("no such share".into()));
    let patiently =
        super::once::patiently(&clock, super::once::PATIENCE_NS, failing(3, offline)).await;
    assert_eq!(patiently.unwrap(), 4);
    let began = clock.now_ns();
    assert!(
        super::once::patiently(&clock, super::once::PATIENCE_NS, failing(9, wrong))
            .await
            .is_err()
    );
    assert_eq!(clock.now_ns(), began);
    let never = super::once::patiently(
        &clock,
        super::once::PATIENCE_NS,
        failing(usize::MAX, offline),
    )
    .await;
    assert!(format!("{:#}", never.unwrap_err()).contains("slow"));
    assert!((HOUR_NS..2 * HOUR_NS).contains(&(clock.now_ns() - began)));
}

/// The kill switch refuses the order at once, and the start is interrupted. The day is over then, also
/// when the switch is off again an hour later.
#[tokio::test(start_paused = true)]
async fn a_refused_order_of_an_interrupted_start_is_not_placed_again() {
    let days = us_days(16);
    let db = Db::new("interrupted-refused");
    let mut once = session(&days, false);
    let halted = RiskLimits {
        kill_switch_armed: true,
        ..limits()
    };
    once.risk = Some(Arc::new(move || Ok(halted)));
    let at = after(&days, 6);
    let said = starts(&mut once, &db, always_in_and_out, &[at]).await;
    assert_eq!(count(&said, "BUY 1 at market, refused"), 1, "{said:#?}");
    interrupt(&db, &serde_json::json!({}));
    once.risk = None;
    let said = starts(&mut once, &db, always_in_and_out, &[at + HOUR_NS]).await;
    let orders = db.open().open_orders().unwrap();
    assert!(orders.is_empty(), "{said:#?}");
}

/// Another strategy with a longer name traded the same share on that evening.
#[tokio::test(start_paused = true)]
async fn the_orders_of_a_strategy_with_a_similar_name_do_not_count() {
    fn named(name: &str) -> Box<dyn Strategy> {
        let rules = "kind='rules'\norder_qty='1'\nentry=['close > 0']\nexit=['close < 1']";
        from_file(&format!("name='{name}'\n{rules}"), &[AAPL])
    }
    let days = us_days(16);
    let db = Db::new("similar-names");
    let at = after(&days, 6);
    let builds: [Build; 5] = [
        || named("each-2"),
        || named("each-stop-x"),
        || named("my-each"),
        || named("each2"),
        || named("each"),
    ];
    for (n, build) in builds.into_iter().enumerate() {
        let mut once = session(&days, false);
        let said = starts(&mut once, &db, build, &[at + n as i64 * MINUTE_NS]).await;
        assert_eq!(count(&said, "orders already"), 0, "{said:#?}");
        assert_eq!(
            count(&said, "waiting for the next open: 1."),
            1,
            "{said:#?}"
        );
        assert_eq!(db.open().open_orders().unwrap().len(), n + 1, "{said:#?}");
    }
}

/// The close came so late that `run` decided on it in the next session, and then it was stopped. That
/// order says nothing about the day it was placed on.
#[tokio::test(start_paused = true)]
async fn a_late_decision_of_run_does_not_take_the_next_day_with_it() {
    let days = us_days(16);
    let db = Db::new("late-run");
    let mut on = session(&days, false);
    on.keeps_days = true;
    let late_ns = days[7].open_ts_ns + 4 * HOUR_NS;
    on.late = Some((days[6].open_ts_ns, late_ns - days[6].close_ts_ns));
    let from = after(&days, 5);
    let said = on
        .run(&db, always_in_and_out(), from, late_ns + 2 * HOUR_NS)
        .await;
    assert_eq!(count(&said, "BUY 1 at market"), 1, "{said:#?}");
    assert_eq!(db.fills().len(), 1, "{said:#?}");
    let mut once = session(&days, false);
    let said = starts(&mut once, &db, always_in_and_out, &[after(&days, 7)]).await;
    assert_eq!(count(&said, "orders already"), 0, "{said:#?}");
    assert_eq!(count(&said, "SELL 1 at market, waits"), 1, "{said:#?}");
}

/// NVDA is only held and was split today. While nobody answers whether it was, a buy of AAPL would be refused and
/// the day would be over.
#[tokio::test(start_paused = true)]
async fn a_start_waits_for_the_answer_whether_a_holding_was_split() {
    const ASKS: &str = "it is not known whether";
    let days = us_days(25);
    let opens = days.iter().map(|b| b.open_ts_ns);
    let other = walk("NVDA", 6, opens, 13 * HOUR_NS / 2);
    let day = 12;
    for (tag, silent, asks, orders) in [
        ("answered", 0, 0, 1),
        ("late", 3, 1, 1),
        // It goes on without after an hour, and the buy is refused.
        ("never", 300, 1, 0),
        // A holding in rupees does not hold up a buy in dollars.
        ("rupees", 300, 0, 1),
    ] {
        let name = if tag == "rupees" { "INFY.NS" } else { "NVDA" };
        let mut other = other.clone();
        for bar in &mut other {
            bar.instrument = inst(name);
        }
        let db = Db::new(&format!("once-held-{tag}"));
        let split = Split {
            instrument: inst(name),
            ex_ns: days[day].open_ts_ns,
            ratio: SplitRatio::try_new(dec!(10), dec!(1)),
        };
        let old = as_of(&other[day - 1], Some(&split), 0);
        let (mut paper, usd) = (db.open(), inst(name).infer_currency(Currency::USD));
        let cash = Money::new(dec!(100000), usd);
        paper.ensure_currency_cash(cash).unwrap();
        let order = OrderIntent::Submit {
            client_order_id: "held".into(),
            instrument: inst(name),
            side: Side::Buy,
            qty: Qty::new(dec!(1)),
            order_type: OrderType::Market,
            tif: TimeInForce::Gtc,
        };
        let marks = BTreeMap::from([(inst(name), old.open)]);
        let free = CostModel::none();
        paper
            .execute_order_with_marks(&order, old.open, usd, &free, &limits(), &marks)
            .unwrap();
        let bought = rusqlite::Connection::open(db.0.join("paper.db")).unwrap();
        let sql = "UPDATE fills SET ts_ns = ?1, booked_ns = ?1";
        bought.execute(sql, [old.open_ts_ns]).unwrap();
        bought.execute_batch("DELETE FROM last_prices").unwrap();
        drop((paper, bought));

        let mut session = session(&days, false);
        session.only_held = other.clone();
        session.split = Some(split);
        session.refuses = Some(Refusal {
            id: inst(name),
            after_ns: 0,
            times: (0..silent).collect(),
            asked: Arc::default(),
        });
        let at_ns = days[day].close_ts_ns + 10 * MINUTE_NS;
        let (ended, said) = start(&mut session, &db, three_bars, at_ns).await;
        ended.unwrap_or_else(|e| panic!("{tag}: {e:#}: {said:#?}"));
        assert_eq!(count(&said, ASKS), asks, "{tag}: {said:#?}");
        let waiting = db.open().open_orders().unwrap();
        assert_eq!(waiting.len(), orders, "{tag}: {said:#?}");
    }
}

/// The buy of one evening waits for the open, and that day nobody answers whether NVDA was split. The next evening
/// decides anew, so the old buy ends there: it could fill later and miss the signal that sells it.
#[tokio::test(start_paused = true)]
async fn a_buy_that_is_held_up_ends_with_the_next_decision() {
    let days = us_days(25);
    let opens = days.iter().map(|b| b.open_ts_ns);
    let other = walk("NVDA", 6, opens, 13 * HOUR_NS / 2);
    let day = 12;
    let split = Split {
        instrument: inst("NVDA"),
        ex_ns: days[day].open_ts_ns,
        ratio: SplitRatio::try_new(dec!(10), dec!(1)),
    };
    let db = Db::new("once-held-up");
    let old = as_of(&other[day - 1], Some(&split), 0);
    let (mut paper, usd) = (db.open(), Currency::USD);
    let cash = Money::new(dec!(100000), usd);
    paper.ensure_currency_cash(cash).unwrap();
    let order = OrderIntent::Submit {
        client_order_id: "held".into(),
        instrument: inst("NVDA"),
        side: Side::Buy,
        qty: Qty::new(dec!(1)),
        order_type: OrderType::Market,
        tif: TimeInForce::Gtc,
    };
    let (free, marks) = (
        CostModel::none(),
        BTreeMap::from([(inst("NVDA"), old.open)]),
    );
    let sent = days[day - 1].open_ts_ns - 1;
    paper
        .submit_for_next_price(&order, old.open, usd, &free, &limits(), &marks, sent)
        .unwrap();
    let price = stockwise_engine::fill::price_quote(inst("NVDA"), old.open, sent + 1);
    paper
        .on_market(&price, &limits(), &marks, sent + 1)
        .unwrap();
    assert_eq!(paper.positions().unwrap().len(), 1);
    drop(paper);

    let mut session = session(&days, false);
    session.only_held = other;
    session.split = Some(split);
    session.refuses = Some(Refusal {
        id: inst("NVDA"),
        after_ns: days[day].open_ts_ns,
        times: (0..1000).collect(),
        asked: Arc::default(),
    });
    let evening = |n: usize| days[n].close_ts_ns + 10 * MINUTE_NS;
    let said = starts(&mut session, &db, three_bars, &[evening(day - 1)]).await;
    let first = db.open().open_orders().unwrap();
    assert_eq!(first.len(), 1, "{said:#?}");

    let said = starts(&mut session, &db, three_bars, &[evening(day)]).await;
    assert!(db.open().open_orders().unwrap().is_empty(), "{said:#?}");
    assert_eq!(count(&said, "ended without a fill"), 1, "{said:#?}");
    // With an answer the next evening buys again, and the day after it fills.
    session.refuses = None;
    let two = [evening(day + 1), evening(day + 2)];
    let said = starts(&mut session, &db, three_bars, &two).await;
    let held = db.open().positions().unwrap();
    let held: Vec<_> = held
        .iter()
        .map(|p| (p.instrument.symbol(), p.net_qty()))
        .collect();
    assert_eq!(held, [(AAPL, dec!(3)), ("NVDA", dec!(10))], "{said:#?}");
}

/// Started soon after normal trading in India, it waits for the price of the closing auction and says so.
#[tokio::test(start_paused = true)]
async fn a_start_before_the_closing_auction_is_over_waits_for_it() {
    let days = indian_days(12);
    let build: Build = || {
        from_file(
            "name='each'\nkind='rules'\norder_qty='1'\nentry=['close > 0']\nexit=['close > 100000']\nexit_after_bars=1",
            &[RELIANCE],
        )
    };
    let end = days[6].close_ts_ns;
    let mut early = days[6].clone();
    early.close = early.low;
    for (n, minutes) in [1, 9, 29, 31].into_iter().enumerate() {
        let db = Db::new(&format!("auction-once-{n}"));
        let mut once = session(&days, false);
        once.before_final = Some((early.clone(), end + 16 * MINUTE_NS));
        let said = starts(&mut once, &db, build, &[end + minutes * MINUTE_NS]).await;
        assert_eq!(db.open().open_orders().unwrap().len(), 1, "{said:#?}");
        let close = days[6].close.as_decimal();
        assert_eq!(count(&said, &format!("close {close}")), 1, "{said:#?}");
        let why = "until the closing auction is over and free prices show it, 10:";
        assert_eq!(count(&said, why), usize::from(minutes < 30), "{said:#?}");
        assert_eq!(count(&said, "missed"), 0, "{said:#?}");
    }
}

#[path = "run_limit_tests.rs"]
pub(super) mod limit_days;

/// `each` names its stops `each-stop-<number>`, as a strategy called `each-stop` names its purchases. That one
/// decides first on the same share, and `each` must not take its order for its own.
#[tokio::test(start_paused = true)]
async fn a_strategy_whose_name_ends_in_stop_does_not_decide_for_another() {
    let days = us_days(12);
    fn named(name: &str) -> Box<dyn Strategy> {
        let text = format!(
            "name='{name}'\nkind='rules'\norder_qty='1'\nentry=['close > 0']\nexit=['close > 100000']"
        );
        from_file(&text, &[AAPL])
    }
    let db = Db::new("once-name-stop");
    let mut once = session(&days, false);
    let evening = [after(&days, 8)];
    starts(&mut once, &db, || named("each-stop"), &evening).await;
    assert_eq!(db.open().open_orders().unwrap().len(), 1);
    let said = starts(&mut once, &db, || named("each"), &evening).await;
    assert_eq!(count(&said, "there are orders already"), 0, "{said:#?}");
    assert_eq!(count(&said, "AAPL close"), 1, "{said:#?}");
}

/// The id `run-<time>-each-stop-1` can be a stop of `each` and an order of `each-stop`. The notes of the start at that
/// time say whose it is.
#[tokio::test(start_paused = true)]
async fn the_notes_of_a_start_say_whose_order_it_is() {
    let days = us_days(12);
    fn named(name: &str) -> Box<dyn Strategy> {
        let text = format!(
            "name='{name}'\nkind='rules'\norder_qty='1'\nentry=['close > 0']\nexit=['close > 100000']"
        );
        from_file(&text, &[AAPL])
    }
    let (evening, usd) = (after(&days, 8), Currency::USD);
    // Who placed the sale, by the notes, and which strategy is started then. Without notes the name decides.
    for (n, (noted, starts_now, is_own)) in [
        (Some("each"), "each-stop", false),
        (Some("each-stop"), "each-stop", true),
        (Some("each-stop"), "each", false),
        (Some("each"), "each", true),
        (None, "each-stop", true),
        (None, "each", true),
    ]
    .into_iter()
    .enumerate()
    {
        let db = Db::new(&format!("once-whose-{n}"));
        let mut paper = db.open();
        paper
            .ensure_currency_cash(Money::new(dec!(100000), usd))
            .unwrap();
        let (price, none) = (days[8].close, CostModel::none());
        let marks = BTreeMap::from([(inst(AAPL), price)]);
        let order = |id: String, side| OrderIntent::Submit {
            client_order_id: id,
            instrument: inst(AAPL),
            side,
            qty: Qty::new(dec!(3)),
            order_type: OrderType::Market,
            tif: TimeInForce::Day,
        };
        let held = order("cli-1".into(), Side::Buy);
        paper
            .execute_order(&held, price, usd, &none, &limits())
            .unwrap();
        let sale = order(format!("run-{evening}-each-stop-1"), Side::Sell);
        paper
            .submit_for_next_price(&sale, price, usd, &none, &limits(), &marks, evening)
            .unwrap();
        drop(paper);
        if let Some(name) = noted {
            let folder = db.0.join("run-history");
            std::fs::create_dir_all(&folder).unwrap();
            let start = serde_json::json!({ "start": {
                "started_ns": evening, "strategy": name, "name": name, "file": null, "params": "", "size": null,
                "symbols": ["AUTO:AAPL"], "resolution": "1d", "risk": limits(),
            } });
            std::fs::write(
                folder.join(format!("{evening}-7.jsonl")),
                format!("{start}\n"),
            )
            .unwrap();
        }
        let mut once = session(&days, false);
        let build: Build = if starts_now == "each" {
            || named("each")
        } else {
            || named("each-stop")
        };
        let said = starts(&mut once, &db, build, &[evening + HOUR_NS]).await;
        let taken = count(&said, "there are orders already");
        assert_eq!(taken, usize::from(is_own), "{n}: {said:#?}");
        assert_eq!(
            count(&said, "AAPL close"),
            usize::from(!is_own),
            "{n}: {said:#?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn run_once_on_a_known_holiday_names_it_decides_on_the_day_before_and_keeps_waiting_orders() {
    let days = us_bars_from("NYSE:IBM", "2027-06-21", 15, &["2027-07-05"]);
    let fri = days
        .iter()
        .position(|b| bar_time(SegmentKind::Bars1d, b.open_ts_ns) == "2027-07-02")
        .unwrap();
    let db = Db::new("once-known-holiday");
    let mut once = session(&days, false);
    let build: Build = || {
        from_file(
            "name='each'\nkind='rules'\norder_qty='1'\nentry=['close > 0']\nexit=['close > 100000']\nexit_after_bars=1",
            &["NYSE:IBM"],
        )
    };
    let earlier: Vec<_> = (5..fri).map(|n| after(&days, n)).collect();
    starts(&mut once, &db, build, &earlier).await;
    // Start during Monday 2027-07-05's usual hours (Independence Day observed): no "is not clear",
    // decides on Friday 2027-07-02, names the holiday, and keeps the waiting order open.
    let mon_noon = at("2027-07-05T16:00:00Z");
    let said = starts(&mut once, &db, build, &[mon_noon]).await;
    assert_eq!(count(&said, "is not clear"), 0, "{said:#?}");
    assert_eq!(
        count(
            &said,
            "is closed on 2027-07-05 (Independence Day (observed))"
        ),
        1,
        "{said:#?}"
    );
    assert_eq!(count(&said, "2027-07-02 NYSE:IBM close"), 1, "{said:#?}");
    let orders = db.open().open_orders().unwrap();
    assert_eq!(orders.len(), 1, "{said:#?}");
    // Second start Monday evening: nothing new, waiting order is still open and not lost.
    let said = starts(&mut once, &db, build, &[at("2027-07-05T21:30:00Z")]).await;
    assert_eq!(count(&said, "nothing to decide"), 1, "{said:#?}");
    assert_eq!(
        count(
            &said,
            "is closed on 2027-07-05 (Independence Day (observed))"
        ),
        1,
        "{said:#?}"
    );
    assert_eq!(db.open().open_orders().unwrap(), orders);
    // Start after Tuesday 2027-07-06 fills at Tuesday's open.
    starts(&mut once, &db, build, &[after(&days, fri + 1)]).await;
    assert!(
        db.fills()
            .iter()
            .any(|f| f.ts_ns == days[fri + 1].open_ts_ns),
        "{:?}",
        db.fills()
    );
}

#[tokio::test(start_paused = true)]
async fn run_once_matches_run_and_backtest_across_a_holiday_and_a_weekend_session() {
    // 1. Holiday: NYSE:IBM across 2027-07-05.
    let ibm = us_bars_from("NYSE:IBM", "2027-06-21", 15, &["2027-07-05"]);
    let build_ibm: Build = || {
        from_file(
            "name='each'\nkind='rules'\norder_qty='1'\nentry=['close > 0']\nexit=['close > 100000']\nexit_after_bars=1",
            &["NYSE:IBM"],
        )
    };
    let want = backtest_from(build_ibm(), &ibm, 6);
    let mut on = session(&ibm, false);
    let stayed = stayed_on(
        "ibm-hol",
        &mut on,
        build_ibm,
        after(&ibm, 5),
        after(&ibm, 14),
    )
    .await;
    let db = Db::new("once-ibm-hol");
    let mut once = session(&ibm, false);
    let at_times: Vec<_> = (6..=14).map(|n| after(&ibm, n)).collect();
    starts(&mut once, &db, build_ibm, &at_times).await;
    assert_eq!(stayed, want);
    assert_eq!(trades(&db.fills(), &ibm), want);

    // 2. Weekend session: INFY.NS across Budget Sunday 2026-02-01.
    let mut opens: Vec<i64> = (0..18)
        .filter(|d| d % 7 < 5 && *d != 7)
        .map(|d| at("2026-01-19T03:45:00Z") + d * DAY_NS)
        .collect();
    opens.push(at("2026-02-01T03:45:00Z"));
    opens.sort();
    let infy = walk("INFY.NS", 9, opens.into_iter(), 25 * HOUR_NS / 4);
    let build_infy: Build = || {
        from_file(
            "name='each'\nkind='rules'\norder_qty='1'\nentry=['close > 0']\nexit=['close > 100000']\nexit_after_bars=1",
            &["INFY.NS"],
        )
    };
    let budget = infy
        .iter()
        .position(|b| bar_time(SegmentKind::Bars1d, b.open_ts_ns) == "2026-02-01")
        .unwrap();
    let want = backtest_from(build_infy(), &infy, budget - 2);
    let mut on = session(&infy, false);
    let from = infy[budget - 3].close_ts_ns + 40 * MINUTE_NS;
    let to = infy[infy.len() - 1].close_ts_ns + 45 * MINUTE_NS;
    let stayed = stayed_on("infy-sun", &mut on, build_infy, from, to).await;
    let db = Db::new("once-infy-sun");
    let mut once = session(&infy, false);
    let at_times: Vec<_> = (budget - 2..infy.len())
        .map(|n| infy[n].close_ts_ns + 40 * MINUTE_NS)
        .collect();
    starts(&mut once, &db, build_infy, &at_times).await;
    assert_eq!(stayed, want);
    assert_eq!(trades(&db.fills(), &infy), want);
}

#[tokio::test(start_paused = true)]
async fn run_once_lets_a_regular_price_win_over_a_listed_holiday() {
    let days = us_bars_from("NYSE:IBM", "2027-06-21", 15, &[]);
    let mon = days
        .iter()
        .position(|b| bar_time(SegmentKind::Bars1d, b.open_ts_ns) == "2027-07-05")
        .unwrap();
    let build: Build = || {
        from_file(
            "name='each'\nkind='rules'\norder_qty='1'\nentry=['close > 0']\nexit=['close > 100000']\nexit_after_bars=1",
            &["NYSE:IBM"],
        )
    };
    // During Monday 2027-07-05 with an unfinished session quote, Friday counts as missed (Over).
    let db = Db::new("once-price-wins-midday");
    let mut once = session(&days, false);
    let earlier: Vec<_> = (5..mon - 1).map(|n| after(&days, n)).collect();
    starts(&mut once, &db, build, &earlier).await;
    let said = starts(&mut once, &db, build, &[at("2027-07-05T16:00:00Z")]).await;
    assert_eq!(count(&said, "missed 2027-07-02"), 1, "{said:#?}");
    assert_eq!(count(&said, "is closed on 2027-07-05"), 0, "{said:#?}");
    // After close on Monday 2027-07-05, Monday's bar IS decided on.
    let said = starts(&mut once, &db, build, &[after(&days, mon)]).await;
    assert_eq!(count(&said, "2027-07-05 NYSE:IBM close"), 1, "{said:#?}");
    assert_eq!(count(&said, "is closed on 2027-07-05"), 0, "{said:#?}");
}

/// Monday 2027-07-05 is in the list as a holiday, and here its market is open.
#[tokio::test(start_paused = true)]
async fn run_once_does_not_take_a_failed_answer_for_a_holiday() {
    let days = us_bars_from("NYSE:IBM", "2027-06-21", 15, &[]);
    let mon = days
        .iter()
        .position(|b| bar_time(SegmentKind::Bars1d, b.open_ts_ns) == "2027-07-05")
        .unwrap();
    let build: Build = || {
        from_file(
            "name='each'\nkind='rules'\norder_qty='1'\nentry=['close > 0']\nexit=['close > 100000']\nexit_after_bars=1",
            &["NYSE:IBM"],
        )
    };
    // On Monday evening, with Friday decided on, one of the requests fails.
    for nth in 0..5 {
        let db = Db::new(&format!("once-failed-request-{nth}"));
        let mut once = session(&days, false);
        let earlier: Vec<_> = (5..mon).map(|n| after(&days, n)).collect();
        starts(&mut once, &db, build, &earlier).await;
        once.refuses = Some(Refusal {
            id: inst("NYSE:IBM"),
            after_ns: 0,
            times: vec![nth],
            asked: Arc::default(),
        });
        let said = starts(&mut once, &db, build, &[after(&days, mon)]).await;
        let decided = count(&said, "2027-07-05 NYSE:IBM close");
        assert_eq!(decided, 1, "{nth}: {said:#?}");
        assert_eq!(count(&said, "is closed on"), 0, "{nth}: {said:#?}");
    }
    // Friday is still to be decided on. The question about Monday fails for a while, and a quote answers it.
    for first in 4..7 {
        let db = Db::new(&format!("once-quote-answers-{first}"));
        let mut once = session(&days, false);
        let earlier: Vec<_> = (5..mon - 1).map(|n| after(&days, n)).collect();
        starts(&mut once, &db, build, &earlier).await;
        once.refuses = Some(Refusal {
            id: inst("NYSE:IBM"),
            after_ns: 0,
            times: (first..20).step_by(3).collect(),
            asked: Arc::default(),
        });
        let said = starts(&mut once, &db, build, &[after(&days, mon)]).await;
        let decided = count(&said, "2027-07-05 NYSE:IBM close");
        assert_eq!(decided, 1, "{first}: {said:#?}");
    }
    // While Monday's market is open, Friday is too late. Without a quote of Monday nobody knows that.
    for (tag, minutes, late) in [("none", 150, None), ("late", 10, Some(20 * MINUTE_NS))] {
        let db = Db::new(&format!("once-open-holiday-{tag}"));
        let mut once = session(&days, false);
        let earlier: Vec<_> = (5..mon - 1).map(|n| after(&days, n)).collect();
        starts(&mut once, &db, build, &earlier).await;
        let before = db.open().open_orders().unwrap();
        once.no_quotes = late.is_none();
        once.slow = late.map(|by| (inst("NYSE:IBM"), by));
        let now = days[mon].open_ts_ns + minutes * MINUTE_NS;
        let said = starts(&mut once, &db, build, &[now]).await;
        assert_eq!(count(&said, "is not clear"), 1, "{tag}: {said:#?}");
        assert_eq!(count(&said, "is closed on"), 0, "{tag}: {said:#?}");
        assert_eq!(
            count(&said, "2027-07-02 NYSE:IBM close"),
            0,
            "{tag}: {said:#?}"
        );
        let new = db.open().open_orders().unwrap();
        assert!(new.iter().all(|o| before.contains(o)), "{tag}: {said:#?}");
    }
}

#[tokio::test(start_paused = true)]
async fn run_once_after_2027_notes_list_ended_once_and_respects_user_holidays() {
    use stockwise_bus::holidays::{ExtraDay, HolidayScope};
    let ibm = us_bars_from("NYSE:IBM", "2028-01-03", 10, &[]);
    let db = Db::new("once-ended-2028");
    let mut once = session(&ibm, false);
    let said = starts(&mut once, &db, sma, &[after(&ibm, 6)]).await;
    assert_eq!(
        count(&said, "NYSE holiday list ended after 2027"),
        1,
        "{said:#?}"
    );

    let nq = us_bars_from("NASDAQ:AAPL", "2027-04-05", 12, &["2027-04-14"]);
    let tue = nq
        .iter()
        .position(|b| bar_time(SegmentKind::Bars1d, b.open_ts_ns) == "2027-04-13")
        .unwrap();
    let db = Db::new("once-user-holiday");
    let mut once = session(&nq, false);
    once.holidays = ExtraDays::new(vec![ExtraDay {
        scope: HolidayScope::Nasdaq,
        date: NaiveDate::from_ymd_opt(2027, 4, 14).unwrap(),
        name: "User Holiday".into(),
        session: None,
    }]);
    let build: Build = || {
        from_file(
            "name='each'\nkind='rules'\norder_qty='1'\nentry=['close > 0']\nexit=['close > 100000']",
            &["NASDAQ:AAPL"],
        )
    };
    let earlier: Vec<_> = (5..tue).map(|n| after(&nq, n)).collect();
    starts(&mut once, &db, build, &earlier).await;
    let said = starts(&mut once, &db, build, &[at("2027-04-14T16:00:00Z")]).await;
    assert_eq!(count(&said, "is not clear"), 0, "{said:#?}");
    assert_eq!(
        count(&said, "is closed on 2027-04-14 (User Holiday)"),
        1,
        "{said:#?}"
    );
}

#[tokio::test(start_paused = true)]
async fn no_wait_trades_fresh_rules_symbols_and_fails_fast_for_missing_one() {
    let days = us_days(16);
    let both: Build = || {
        from_file(
            "name='both'\nkind='rules'\nsize='15%'\nentry=['close > 0']\nexit=['close < 1']",
            &[AAPL, "MSFT"],
        )
    };
    let db = Db::new("no-wait-partial-rules");
    let mut once = session(&with_second(&days), false);
    once.no_wait = true;
    let day = days[6].open_ts_ns;
    once.daily
        .retain(|b| b.instrument == inst(AAPL) || b.open_ts_ns != day);
    let (ended, said) = start(&mut once, &db, both, after(&days, 6)).await;
    let why = format!("{:#}", ended.unwrap_err());
    assert!(why.contains("MSFT") && !why.contains("AAPL"), "{why}");
    assert!(!why.contains("within an hour"), "{why}");
    assert_eq!(count(&said, "waiting up to an hour"), 0, "{said:#?}");
    assert_eq!(count(&said, "AUTO:AAPL close"), 1, "{said:#?}");
    let orders = db.open().open_orders().unwrap();
    assert_eq!(orders.len(), 1, "{orders:?}");
    assert_eq!(orders[0].instrument, inst(AAPL));
}

#[tokio::test(start_paused = true)]
async fn no_wait_on_basket_places_nothing_and_fails_fast_when_one_bar_is_missing() {
    let days = us_days(16);
    let db = Db::new("no-wait-partial-basket");
    let mut once = session(&with_second(&days), true);
    once.no_wait = true;
    let day = days[6].open_ts_ns;
    once.daily
        .retain(|b| b.instrument == inst(AAPL) || b.open_ts_ns != day);
    let (ended, said) = start(&mut once, &db, weekly, after(&days, 6)).await;
    let why = format!("{:#}", ended.unwrap_err());
    assert!(why.contains("MSFT") && !why.contains("AAPL"), "{why}");
    assert!(!why.contains("within an hour"), "{why}");
    assert_eq!(count(&said, "waiting up to an hour"), 0, "{said:#?}");
    assert!(db.open().open_orders().unwrap().is_empty(), "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn no_wait_fails_fast_when_reference_bar_is_missing() {
    let days = us_days(16);
    let looks: Build = || {
        let text = "name='looks'\nkind='rules'\norder_qty='1'\nentry=['close of MSFT > 0']\nexit=['close < 1']";
        let spec: TomlStrategySpec = toml::from_str(text).unwrap();
        spec.with_symbols(&[inst(AAPL)])
            .with_references(Vec::new())
            .build()
            .unwrap()
    };
    let db = Db::new("no-wait-ref");
    let mut once = session(&days, false);
    once.no_wait = true;
    let opens = days.iter().map(|b| b.open_ts_ns - MINUTE_NS);
    once.references = walk("MSFT", 6, opens, 13 * HOUR_NS / 2);
    once.late = Some((once.references[6].open_ts_ns, 9 * HOUR_NS));
    let (ended, said) = start(&mut once, &db, looks, after(&days, 6)).await;
    let why = format!("{:#}", ended.unwrap_err());
    assert!(why.contains("MSFT") && !why.contains("AAPL"), "{why}");
    assert!(!why.contains("for an hour"), "{why}");
    assert_eq!(count(&said, "waiting up to an hour"), 0, "{said:#?}");
    assert!(db.open().open_orders().unwrap().is_empty(), "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn no_wait_fails_fast_on_transient_network_errors() {
    let clock = TestClock::at(0, None);
    let attempts = std::cell::Cell::new(0usize);
    let err = super::once::patiently(&clock, 0, async || {
        attempts.set(attempts.get() + 1);
        Err::<(), _>(anyhow::Error::from(VenueError::Disconnected(
            "offline".into(),
        )))
    })
    .await
    .unwrap_err();
    assert_eq!(attempts.get(), 1);
    assert_eq!(clock.now_ns(), 0);
    let why = format!("{err:#}");
    assert!(
        why.contains("offline") && !why.contains("for an hour"),
        "{why}"
    );

    let days = us_days(16);
    let db = Db::new("no-wait-down");
    let mut once = session(&days, false);
    once.no_wait = true;
    let at = after(&days, 6);
    once.down = Some((at, at + 20 * MINUTE_NS));
    let (ended, said) = start(&mut once, &db, always_in_and_out, at).await;
    let why = format!("{:#}", ended.unwrap_err());
    assert!(!why.contains("within an hour"), "{why}");
    assert_eq!(count(&said, "waiting up to an hour"), 0, "{said:#?}");
    assert!(db.open().open_orders().unwrap().is_empty(), "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn no_wait_succeeds_normally_when_all_bars_are_present() {
    let days = us_days(16);
    let both: Build = || {
        from_file(
            "name='both'\nkind='rules'\nsize='15%'\nentry=['close > 0']\nexit=['close < 1']",
            &[AAPL, "MSFT"],
        )
    };
    let db = Db::new("no-wait-all-present");
    let mut once = session(&with_second(&days), false);
    once.no_wait = true;
    let (ended, said) = start(&mut once, &db, both, after(&days, 6)).await;
    ended.unwrap_or_else(|e| panic!("{e:#}: {said:#?}"));
    assert_eq!(db.open().open_orders().unwrap().len(), 2, "{said:#?}");
}
