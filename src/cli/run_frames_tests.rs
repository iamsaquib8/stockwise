//! The real loop on bars that are built from saved ones: it trades as a backtest on the same bars does.

use super::*;

/// Sessions before 1 June 2026, so that the trading hours are known.
pub(super) fn sessions() -> Vec<Bar> {
    let day = at("2026-05-25T13:30:00Z");
    walk(AAPL, 1, (0..5).map(|d| day + d * DAY_NS), 13 * HOUR_NS / 2)
}

/// The minutes of `count` sessions from Monday 1 June 2026 on, and their hours.
pub(super) fn hourly_days(count: i64) -> (Vec<Bar>, Vec<Bar>) {
    let minutes = minutes(AAPL, 0, count);
    let hours = TimeFrame::H1.build(minutes.clone(), KNOWN).unwrap();
    assert_eq!(hours.len() as i64, 7 * count);
    (minutes, hours)
}

const KNOWN: Known = Known {
    from: None,
    to: i64::MAX,
    now: i64::MAX,
};

/// `bars` at prices that swing from each `per` bars to the next, so that a strategy on built bars trades
/// often. `shift` moves the swings.
pub(super) fn swinging(mut bars: Vec<Bar>, per: usize, shift: usize) -> Vec<Bar> {
    const LEVELS: [usize; 10] = [0, 50, 90, 40, 10, 70, 30, 100, 60, 20];
    for (n, bar) in bars.iter_mut().enumerate() {
        let level = 1000 + LEVELS[(n / per + shift) % LEVELS.len()];
        let price = |v: usize| px(Decimal::from(v));
        (bar.open, bar.close) = (price(level + n % 5), price(level + n * 3 % 7));
        (bar.high, bar.low) = (price(level + 8), price(level - 1));
    }
    bars
}

fn minutes(symbol: &str, shift: usize, count: i64) -> Vec<Bar> {
    let first = at("2026-06-01T13:30:00Z");
    let opens = (0..count).flat_map(|d| (0..390).map(move |m| first + d * DAY_NS + m * MINUTE_NS));
    swinging(walk(symbol, 1, opens, MINUTE_NS), 60, shift)
}

/// Days whose prices swing from week to week.
pub(super) fn weekly_days(count: i64) -> Vec<Bar> {
    swinging(us_days(count), 5, 0)
}

pub(super) fn by_hour(minutes: &[Bar]) -> Session1 {
    let mut session = Session1::daily(minutes);
    session.kind = SegmentKind::Bars1m;
    session.frame = Some(TimeFrame::H1);
    session.daily = sessions();
    // A quote comes within the first half of a minute, which has the open.
    session.poll_secs = Some(20);
    session
}

pub(super) fn by_week(days: &[Bar]) -> Session1 {
    let mut session = Session1::daily(days);
    session.frame = Some(TimeFrame::W1);
    session.poll_secs = Some(1_800);
    session
}

pub(super) fn weeks(days: &[Bar]) -> Vec<Bar> {
    TimeFrame::W1.build(days.to_vec(), KNOWN).unwrap()
}

/// Shortly after bar `n` has ended.
fn soon(bars: &[Bar], n: usize) -> i64 {
    bars[n].close_ts_ns + 2 * MINUTE_NS
}

/// Trades more often than [`sma`]: the loop goes through every half minute of a week.
fn quick() -> Box<dyn Strategy> {
    Box::new(SmaCrossStrategy::new("quick", 1, 3, Qty::new(dec!(3))))
}

fn quick_trailing() -> Box<dyn Strategy> {
    Box::new(TrailingStopStrategy::new(quick(), Some(dec!(1)), None))
}

fn decisions(said: &[String]) -> Vec<&String> {
    said.iter().filter(|s| s.contains(" close ")).collect()
}

async fn trades_by_the_hour(tag: &str, strategy: fn() -> Box<dyn Strategy>) {
    let (minutes, hours) = hourly_days(3);
    let last = hours.len() - 1;
    // `run` starts to trade after the first five, with nothing in the account.
    let first = if tag == "three" { 5 } else { 0 };
    let want = backtest_from(strategy(), &hours, first);
    let want: Vec<_> = want
        .into_iter()
        .filter(|t| t.0 > hours[4].open_ts_ns)
        .collect();
    assert!(want.len() > 3, "{want:?}");
    let db = Db::new(&format!("hours-{tag}"));
    let said = by_hour(&minutes)
        .run(&db, strategy(), soon(&hours, 4), soon(&hours, last))
        .await;
    assert_eq!(trades(&db.fills(), &hours), want, "{tag} {said:#?}");
    let decided = decisions(&said);
    assert_eq!(decided.len(), last - 4, "{said:#?}");
    // The last bar of a day is half an hour, and named by its start.
    assert!(decided[1].starts_with("2026-06-01 19:30 UTC"), "{said:#?}");
    assert!(said[0].contains("AAPL, hourly bars"), "{said:#?}");
    let first = "The first bar to trade on ends at 2026-06-01 19:30 UTC";
    assert!(said[0].contains(first), "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn hourly_bars_trade_as_in_the_backtest() {
    trades_by_the_hour("quick", quick).await;
}

#[tokio::test(start_paused = true)]
async fn hourly_bars_with_an_exit_after_some_bars_trade_as_in_the_backtest() {
    trades_by_the_hour("three", three_bars).await;
}

#[tokio::test(start_paused = true)]
async fn five_minute_bars_trade_as_in_the_backtest() {
    let minutes = swinging(minutes(AAPL, 0, 1), 5, 0);
    let bars = TimeFrame::M5.build(minutes.clone(), KNOWN).unwrap();
    let mut session = by_hour(&minutes);
    session.frame = Some(TimeFrame::M5);
    let want = backtest_from(quick(), &bars, 2);
    assert!(want.len() > 8, "{want:?}");
    let db = Db::new("five");
    let from = bars[2].close_ts_ns + 10 * SECOND_NS;
    session.run(&db, quick(), from, soon(&bars, 77)).await;
    assert_eq!(trades(&db.fills(), &bars), want);
}

async fn trades_by_the_week(tag: &str, strategy: fn() -> Box<dyn Strategy>) {
    // Without a Friday and, two weeks later, a Monday.
    let mut days = weekly_days(65);
    for day in ["2026-04-03", "2026-04-13"] {
        let holiday = at(&format!("{day}T13:30:00Z"));
        let before = days.len();
        days.retain(|b| b.open_ts_ns != holiday);
        assert_eq!(days.len(), before - 1);
    }
    let weeks = weeks(&days);
    assert_eq!(weeks.len(), 13);
    let want = backtest(strategy(), &weeks[3..]);
    assert!(want.len() > 2, "{want:?}");
    let db = Db::new(&format!("weeks-{tag}"));
    // It sees the first weeks before it starts, and trades none of them.
    let mut session = by_week(&days);
    session.bars.retain(|b| b.open_ts_ns >= weeks[3].open_ts_ns);
    session.daily = session.bars.clone();
    let said = session
        .run(&db, strategy(), after(&weeks, 3), after(&weeks, 12))
        .await;
    assert_eq!(trades(&db.fills(), &weeks), want, "{tag} {said:#?}");
    let decided = decisions(&said);
    assert_eq!(decided.len(), 9, "{said:#?}");
    // The week of Good Friday is over on Saturday.
    let first = decided[0];
    assert!(
        first.starts_with("week to 2026-04-02 AUTO:AAPL close"),
        "{first}"
    );
    let late = |s: &&String| s.contains("no closing price for");
    let late = said.iter().find(late).unwrap();
    assert!(late.contains("on 2026-04-03 yet"), "{late}");
    assert!(late.contains("on Saturday at 12:00 UTC"), "{late}");
}

#[tokio::test(start_paused = true)]
async fn weekly_bars_trade_as_in_the_backtest() {
    trades_by_the_week("quick", quick).await;
}

#[tokio::test(start_paused = true)]
async fn weekly_bars_with_a_trailing_stop_trade_as_in_the_backtest() {
    trades_by_the_week("trail", quick_trailing).await;
}

#[tokio::test(start_paused = true)]
async fn an_order_decided_on_friday_waits_for_monday() {
    let days = weekly_days(60);
    let weeks = weeks(&days);
    let want = backtest(quick(), &weeks);
    let bought = weeks
        .iter()
        .position(|w| w.open_ts_ns == want[0].0)
        .unwrap();
    // Until Sunday the venue shows the last price of Friday, with a time after the close.
    let db = Db::new("friday");
    let sunday = weeks[bought].open_ts_ns - 12 * HOUR_NS;
    let session = by_week(&days);
    let said = session.run(&db, quick(), after(&weeks, 2), sunday).await;
    assert!(
        said.iter().any(|s| s.contains("BUY 3 at market")),
        "{said:#?}"
    );
    assert!(db.fills().is_empty(), "{:?}", db.fills());
    // The next start finds the order, and Monday's first price fills it.
    let to = weeks[bought].open_ts_ns + HOUR_NS;
    session.run(&db, quick(), sunday, to).await;
    assert_eq!(trades(&db.fills(), &weeks), want[..1]);
}

#[tokio::test(start_paused = true)]
async fn an_hour_waits_for_its_last_minute() {
    let (minutes, hours) = hourly_days(2);
    let end = |n: usize| hours[n].close_ts_ns + 1;
    // The last minute of one hour comes ten minutes late, as with delayed prices.
    let mut session = by_hour(&minutes);
    let last = end(5) - MINUTE_NS;
    session.late = Some((last, 10 * MINUTE_NS));
    // All after it are later still in such a feed.
    session.bars.retain(|b| b.open_ts_ns <= last);
    let db = Db::new("late-minute");
    let said = session
        .run(&db, sma(), soon(&hours, 4), end(5) + 9 * MINUTE_NS)
        .await;
    assert!(decisions(&said).is_empty(), "{said:#?}");
    let said = session
        .run(&db, sma(), soon(&hours, 4), end(5) + 12 * MINUTE_NS)
        .await;
    let close = hours[5].close.as_decimal().normalize();
    let decided = decisions(&said);
    assert_eq!(decided.len(), 1, "{said:#?}");
    assert!(decided[0].contains(&format!("close {close}:")), "{said:#?}");

    // Nothing traded in the last minute. The next trade settles it.
    let thin: Vec<Bar> = minutes
        .iter()
        .filter(|b| b.open_ts_ns != last)
        .cloned()
        .collect();
    let hours = TimeFrame::H1.build(thin.clone(), KNOWN).unwrap();
    let db = Db::new("thin-minute");
    let end = hours[5].close_ts_ns + 3 * MINUTE_NS;
    let said = by_hour(&thin).run(&db, sma(), soon(&hours, 4), end).await;
    let close = hours[5].close.as_decimal().normalize();
    let decided = decisions(&said);
    assert_eq!(decided.len(), 1, "{said:#?}");
    assert!(decided[0].contains(&format!("close {close}:")), "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn hours_wait_for_the_symbol_the_rules_look_at() {
    let (minutes, hours) = hourly_days(3);
    let other = super::frames::minutes("NVDA", 3, 3);
    let looked_at = TimeFrame::H1.build(other.clone(), KNOWN).unwrap();
    let want = backtest_from(follows("NVDA", &looked_at), &hours, 5);
    assert!(want.len() > 3, "{want:?}");
    let mut session = by_hour(&minutes);
    session.references = other;
    let open = sessions()[4].open_ts_ns;
    session.hours = Some((open, open + 13 * HOUR_NS / 2));
    // The last minute of an hour comes late for one that decides something.
    let first = hours
        .iter()
        .position(|h| h.open_ts_ns == want[0].0)
        .unwrap();
    session.late = Some((hours[first].open_ts_ns - MINUTE_NS, 20 * SECOND_NS));
    let db = Db::new("hours-looked-at");
    let said = session
        .run(&db, follows("NVDA", &[]), soon(&hours, 4), soon(&hours, 20))
        .await;
    let when = |all: &[Trade]| -> Vec<_> { all.iter().map(|t| (t.0, t.1)).collect() };
    assert_eq!(when(&trades(&db.fills(), &hours)), when(&want), "{said:#?}");
}

/// The symbol the rules look at has no trading on a Friday, and the share has. Its week is only known to be over
/// on Saturday, and `run` waits for it.
#[tokio::test(start_paused = true)]
async fn a_week_waits_for_a_symbol_without_trading_on_friday() {
    let days = weekly_days(65);
    let opens = days.iter().map(|b| b.open_ts_ns);
    let all = swinging(walk("NVDA", 6, opens, 13 * HOUR_NS / 2), 5, 3);
    let own = weeks(&days);
    for free in [8, 10] {
        let mut other = all.clone();
        other.retain(|b| b.close_ts_ns != own[free].close_ts_ns);
        assert_eq!(other.len(), days.len() - 1);
        let want = backtest_from(follows("NVDA", &weeks(&other)), &own, 7);
        assert!(want.len() > 1, "{want:?}");
        let mut session = by_week(&days);
        session.references = other;
        let db = Db::new(&format!("weeks-free-{free}"));
        let (from, to) = (after(&own, 6), after(&own, 12));
        let said = session.run(&db, follows("NVDA", &[]), from, to).await;
        assert_eq!(trades(&db.fills(), &own), want, "{free} {said:#?}");
    }
}

/// A split in the middle of a week: the strategy starts again on prices of the new shares.
#[tokio::test(start_paused = true)]
async fn a_split_inside_a_week_costs_no_decision() {
    let days = weekly_days(65);
    let opens = days.iter().map(|b| b.open_ts_ns);
    let other = swinging(walk("NVDA", 6, opens, 13 * HOUR_NS / 2), 5, 3);
    let (own, looked_at) = (weeks(&days), weeks(&other));
    let want = backtest_from(follows("NVDA", &looked_at), &own, 7);
    assert!(want.len() > 1, "{want:?}");
    let wednesday = days
        .iter()
        .position(|d| d.open_ts_ns == own[8].open_ts_ns)
        .unwrap()
        + 2;
    let mut session = by_week(&days);
    session.references = other;
    session.split = Some(Split {
        instrument: inst("NVDA"),
        ex_ns: days[wednesday].open_ts_ns,
        ratio: SplitRatio::try_new(dec!(10), dec!(1)),
    });
    let db = Db::new("weeks-split");
    let (from, to) = (after(&own, 6), after(&own, 12));
    let said = session.run(&db, follows("NVDA", &[]), from, to).await;
    let ended_ns = go_on(&mut session, &said, from);
    let said = session.run(&db, follows("NVDA", &[]), ended_ns, to).await;
    assert_eq!(trades(&db.fills(), &own), want, "{said:#?}");
}

#[tokio::test(start_paused = true)]
async fn a_basket_of_weeks_is_brought_to_its_weights() {
    let days = weekly_days(60);
    let mut both = days.clone();
    let opens = days.iter().map(|b| b.open_ts_ns);
    both.extend(walk("MSFT", 21, opens, 13 * HOUR_NS / 2));
    let own = weeks(&days);
    let mut session = by_week(&both);
    session.basket = true;
    let db = Db::new("weeks-basket");
    let said = session
        .run(&db, basket(), after(&own, 5), after(&own, 8))
        .await;
    let fills = db.fills();
    assert_eq!(fills.len(), 2, "{said:#?}");
    // Decided at the end of the first week that it saw, and filled at the next open.
    let monday = own[7].open_ts_ns;
    assert!(
        fills
            .iter()
            .all(|f| (monday..monday + HOUR_NS).contains(&f.ts_ns))
    );
    assert!(said[0].contains("at the end of the next week"), "{said:#?}");
}

#[test]
fn the_newest_week_ends_on_friday_and_that_of_a_coin_on_sunday() {
    let us = Session::from_daily(
        &inst(AAPL),
        &History {
            bars: sessions(),
            ..History::default()
        },
    )
    .unwrap();
    let newest = |session: &Session, symbol: &str, now: &str| {
        let (open, end) = session
            .newest_for(
                &inst(symbol),
                TimeFrame::W1,
                at(now),
                &ExtraDays::default(),
                &BTreeSet::new(),
            )
            .unwrap();
        let text = |ns| {
            DateTime::from_timestamp_nanos(ns)
                .format("%m-%d %H:%M")
                .to_string()
        };
        (text(open), text(end))
    };
    let week = |a: &str, b: &str| (a.to_string(), b.to_string());
    let before = week("06-01 13:30", "06-05 20:00");
    assert_eq!(newest(&us, AAPL, "2026-06-05T20:00:00Z"), before);
    assert_eq!(newest(&us, AAPL, "2026-06-12T19:59:00Z"), before);
    assert_eq!(
        newest(&us, AAPL, "2026-06-05T19:59:00Z"),
        week("05-25 13:30", "05-29 20:00")
    );
    let coin = newest(&Session::ALWAYS, "BTC-USD", "2026-06-08T00:00:00Z");
    assert_eq!(coin, week("06-01 00:00", "06-08 00:00"));
}

/// New York closes at 13:00, and nothing trades in the last three minutes.
#[tokio::test(start_paused = true)]
async fn the_last_bar_before_an_early_close_is_decided_on() {
    let day = swinging(minutes(AAPL, 0, 1), 5, 0);
    let close = at("2026-06-01T17:00:00Z");
    let thin: Vec<Bar> = day.into_iter().take(207).collect();
    let mut session = by_hour(&thin);
    session.frame = Some(TimeFrame::M5);
    session.hours = Some((thin[0].open_ts_ns, close));
    let bars = TimeFrame::M5.build(thin, KNOWN).unwrap();
    assert_eq!(bars[41].close_ts_ns + 1, close);
    let db = Db::new("early-close");
    let end = close + 35 * MINUTE_NS;
    let said = session.run(&db, quick(), soon(&bars, 37), end).await;
    let decided = decisions(&said);
    assert_eq!(decided.len(), 4, "{said:#?}");
    assert!(decided[3].starts_with("2026-06-01 16:55 UTC"), "{said:#?}");
}

/// Trades 15 shares, which is more than a tenth of what `few` lets through.
fn large() -> Box<dyn Strategy> {
    Box::new(SmaCrossStrategy::new("large", 1, 3, Qty::new(dec!(15))))
}

fn few(mut bars: Vec<Bar>, volume: i64) -> Vec<Bar> {
    bars.iter_mut().for_each(|b| b.volume = volume.into());
    bars
}

/// What the loop trades from bar `begin` on, when it is off between each of the times in `off`.
async fn with_breaks(
    tag: &str,
    session: &Session1,
    bars: &[Bar],
    begin: usize,
    off: &[(i64, i64)],
) -> (Vec<Trade>, Vec<String>) {
    let db = Db::new(tag);
    let (mut from, mut said) = (soon(bars, begin), Vec::new());
    let end = soon(bars, bars.len() - 1);
    for (stop, start) in off.iter().copied().chain([(end, end)]) {
        said.extend(session.run(&db, large(), from, stop).await);
        from = start;
    }
    (trades(&db.fills(), bars), said)
}

/// The bars in which an order filled whose next bar and own end decide nothing, so that `run` misses no
/// signal when it is off around that end.
fn quiet_ends(want: &[Trade], bars: &[Bar]) -> Vec<usize> {
    let filled = |n: usize| want.iter().any(|t| t.0 == bars[n].open_ts_ns);
    let last = bars.len() - 1;
    (0..last).filter(|n| filled(*n) && !filled(n + 1)).collect()
}

/// 2 shares trade each minute, so an order gets 12 of them in an hour and 6 in the last half of one.
#[tokio::test(start_paused = true)]
async fn an_hour_limits_an_order_as_in_the_backtest_also_after_a_restart() {
    let minutes = few(hourly_days(3).0, 2);
    let session = by_hour(&minutes);
    let hours = TimeFrame::H1.build(minutes, KNOWN).unwrap();
    let want = backtest(large(), &hours);
    let sizes: BTreeSet<_> = want.iter().map(|t| t.2.as_decimal()).collect();
    assert_eq!(sizes, BTreeSet::from([dec!(6), dec!(12)]), "{want:?}");
    let (got, said) = with_breaks("hour-limit", &session, &hours, 2, &[]).await;
    assert_eq!(got, want, "{said:#?}");

    // Off for a while in the middle of the hour, and off around the end of it.
    let filled = hours
        .iter()
        .position(|h| h.open_ts_ns == want[0].0)
        .unwrap();
    let quiet = quiet_ends(&want, &hours);
    let quiet = quiet.into_iter().find(|n| *n > filled).unwrap();
    let open = |n: usize| hours[n].open_ts_ns;
    let off = [
        (open(filled) + 5 * MINUTE_NS, open(filled) + 25 * MINUTE_NS),
        (open(quiet) + 5 * MINUTE_NS, open(quiet + 1) + 5 * MINUTE_NS),
    ];
    let (got, said) = with_breaks("hour-restart", &session, &hours, 2, &off).await;
    assert_eq!(got, want, "{said:#?}");
}

/// An order that the minutes so far cover does not wait for the end of the hour.
#[tokio::test(start_paused = true)]
async fn an_order_is_booked_before_its_hour_ends() {
    // 15 shares need 150, which are there after a quarter of an hour.
    let minutes = few(hourly_days(1).0, 10);
    let session = by_hour(&minutes);
    let hours = TimeFrame::H1.build(minutes, KNOWN).unwrap();
    let want = backtest(large(), &hours);
    let first = hours
        .iter()
        .position(|h| h.open_ts_ns == want[0].0)
        .unwrap();
    for (tag, minutes, booked) in [("early", 13, 0), ("late", 25, 1)] {
        let db = Db::new(&format!("hour-booked-{tag}"));
        let to = hours[first].open_ts_ns + minutes * MINUTE_NS;
        let said = session
            .run(
                &db,
                large(),
                hours[first - 1].close_ts_ns - 5 * SECOND_NS,
                to,
            )
            .await;
        assert_eq!(db.fills().len(), booked, "{tag} {said:#?}");
    }
}

/// 100 shares trade in a week, so an order gets 10 of them, all at the first open.
#[tokio::test(start_paused = true)]
async fn a_week_limits_an_order_as_in_the_backtest_also_after_a_restart() {
    let days = few(weekly_days(55), 20);
    let session = by_week(&days);
    let weeks = weeks(&days);
    let want = backtest(large(), &weeks);
    assert!(want.len() > 3, "{want:?}");
    assert!(
        want.iter().all(|t| t.2.as_decimal() <= dec!(10)),
        "{want:?}"
    );
    let (got, said) = with_breaks("week-limit", &session, &weeks, 2, &[]).await;
    assert_eq!(got, want, "{said:#?}");

    let filled = weeks
        .iter()
        .position(|w| w.open_ts_ns == want[0].0)
        .unwrap();
    let quiet = quiet_ends(&want, &weeks);
    let quiet = quiet.into_iter().find(|n| *n > filled).unwrap();
    let open = |n: usize| weeks[n].open_ts_ns;
    let off = [
        // From Monday to Wednesday, and from Thursday until the week after has begun.
        (open(filled) + HOUR_NS, open(filled) + 2 * DAY_NS),
        (
            open(quiet) + 3 * DAY_NS + HOUR_NS,
            open(quiet + 1) + HOUR_NS,
        ),
    ];
    let (got, said) = with_breaks("week-restart", &session, &weeks, 2, &off).await;
    assert_eq!(got, want, "{said:#?}");
}

/// The holidays around the new year leave a week in China one trading day. That day is the whole week.
#[tokio::test(start_paused = true)]
async fn a_week_with_one_day_settles_an_order_as_in_the_backtest() {
    let mut days = few(weekly_days(45), 20);
    let full = weeks(&days);
    let filled = backtest(large(), &full)[0].0;
    // Only the Monday on which the first order fills is left of its week.
    let next = filled + 5 * DAY_NS;
    days.retain(|d| d.open_ts_ns <= filled || d.open_ts_ns > next);
    let weeks = weeks(&days);
    let short = weeks.iter().position(|w| w.open_ts_ns == filled).unwrap();
    assert!(weeks[short].close_ts_ns - filled < DAY_NS);
    let want = backtest(large(), &weeks);
    // A tenth of the 20 shares of that day.
    assert_eq!((want[0].0, want[0].2.as_decimal()), (filled, dec!(2)));
    let session = by_week(&days);
    for (tag, off) in [
        ("short-week", vec![]),
        (
            "short-week-off",
            vec![(filled + HOUR_NS, filled + 2 * DAY_NS)],
        ),
    ] {
        let (got, said) = with_breaks(tag, &session, &weeks, 2, &off).await;
        assert_eq!(got, want, "{tag} {said:#?}");
    }
}

/// Friday's price comes ten minutes late, and `run` starts in between. As with days, a bar that had ended
/// before the start places no order. After a week without its Friday nobody can have decided yet.
#[tokio::test(start_paused = true)]
async fn a_start_on_friday_evening_trades_no_week_that_had_ended() {
    let days = weekly_days(60);
    let full = weeks(&days);
    let want = backtest(quick(), &full);
    let bought = full.iter().position(|w| w.open_ts_ns == want[0].0).unwrap();
    let friday = full[bought].open_ts_ns - 3 * DAY_NS;
    let monday = full[bought].open_ts_ns + HOUR_NS;
    let evening = full[bought - 1].close_ts_ns + 5 * MINUTE_NS;

    let mut session = by_week(&days);
    session.late = Some((friday, 10 * MINUTE_NS));
    let db = Db::new("friday-evening");
    let said = session.run(&db, quick(), evening, monday).await;
    let late = "BUY 3 at market, not sent, the bar was already over when it came";
    assert!(said.iter().any(|s| s.contains(late)), "{said:#?}");
    assert!(db.fills().is_empty());

    let mut session = by_week(&days);
    session.bars.retain(|b| b.open_ts_ns != friday);
    session.daily = session.bars.clone();
    let short = weeks(&session.bars);
    let want = backtest(quick(), &short);
    // Also when it starts on Saturday morning, before noon in UTC. From then on the week is an old one.
    let noon = friday.div_euclid(DAY_NS) * DAY_NS + 36 * HOUR_NS;
    for (from, orders) in [(evening, 1), (noon - 6 * HOUR_NS, 1), (noon + HOUR_NS, 0)] {
        let db = Db::new(&format!("no-friday-{from}"));
        let said = session.run(&db, quick(), from, monday).await;
        assert_eq!(trades(&db.fills(), &short), want[..orders], "{said:#?}");
    }
}

/// Friday's official close in Mumbai comes from an auction after 15:30, and is there some time later. The week
/// waits for it, and the last hour of a day, which leaves the auction out, does not.
#[tokio::test(start_paused = true)]
async fn a_week_in_india_waits_for_the_official_close_and_an_hour_does_not() {
    let first = at("2026-11-23T03:45:00Z");
    let length = 375 * MINUTE_NS;
    let opens = (0..40).filter(|d| d % 7 < 5).map(|d| first + d * DAY_NS);
    let days = swinging(walk(RELIANCE, 1, opens, length), 5, 4);
    let weeks = weeks(&days);
    assert_eq!(weeks.len(), 6);
    let mut session = by_week(&days);
    session.poll_secs = Some(60);
    // The strategy buys after the fourth week.
    let end = weeks[3].close_ts_ns + 1;
    assert_eq!(end, at("2026-12-18T10:00:00Z"));
    let last_ns = hours::close_final_ns(&inst(RELIANCE), end - length, end);
    assert!(last_ns > end);
    let first_end = format!("ends at {}", bar_time(SegmentKind::Bars1m, last_ns));
    for (minutes, count) in [(-1, 0), (2, 1)] {
        let db = Db::new(&format!("mumbai-week-{count}"));
        let until = last_ns + minutes * MINUTE_NS;
        let said = session.run(&db, quick(), end - HOUR_NS, until).await;
        assert_eq!(decisions(&said).len(), count, "{minutes} {said:#?}");
        assert!(said[0].contains(&first_end), "{said:#?}");
        assert!(
            said.iter()
                .any(|s| s.contains("a day in India is decided on")),
            "{said:#?}"
        );
    }
    // Started again while the auction runs, it is still in time for the week. After that it is too late.
    let mut orders = Vec::new();
    for (from, in_time) in [
        (end - HOUR_NS, true),
        (end + 15 * MINUTE_NS, true),
        (last_ns + 1, false),
    ] {
        let db = Db::new(&format!("mumbai-week-again-{from}"));
        let said = session.run(&db, quick(), from, last_ns + HOUR_NS).await;
        assert_eq!(decisions(&said).len(), usize::from(in_time), "{said:#?}");
        assert_eq!(said[0].contains(&first_end), in_time, "{said:#?}");
        orders.push(db.open().open_orders().unwrap().len());
    }
    assert_eq!(orders, [1, 1, 0]);

    let opens = (0..375).map(|m| at("2026-12-18T03:45:00Z") + m * MINUTE_NS);
    let minutes = swinging(walk(RELIANCE, 1, opens, MINUTE_NS), 60, 0);
    let mut session = by_hour(&minutes);
    session.daily = days
        .into_iter()
        .filter(|d| d.open_ts_ns < end - DAY_NS)
        .collect();
    let db = Db::new("mumbai-hour");
    let said = session
        .run(&db, quick(), end - 5 * MINUTE_NS, end + MINUTE_NS)
        .await;
    let decided = decisions(&said);
    assert_eq!(decided.len(), 1, "{said:#?}");
    assert!(decided[0].starts_with("2026-12-18 09:45 UTC"), "{said:#?}");
}

/// Nothing of one share is traded for ten minutes now and then, so it has no bar for them. The other one is sold
/// and bought all the same, and sales do not wait at all.
#[tokio::test(start_paused = true)]
async fn a_quiet_share_holds_back_no_order_of_another() {
    let text = "name = \"two\"\nkind = \"rules\"\norder_qty = \"1\"\nentry = [\"close > 0\"]\n\
                exit = [\"close < 1\"]\nexit_after_bars = 1\nmax_positions = 2\n";
    let busy = minutes(AAPL, 0, 1);
    let mut quiet = minutes("MSFT", 3, 1);
    let first_ns = quiet[0].open_ts_ns;
    quiet.retain(|bar| !(20..30).contains(&((bar.open_ts_ns - first_ns) / MINUTE_NS % 50)));
    let all = [busy, quiet].concat();
    let mut session = by_hour(&all);
    (session.frame, session.picks) = (Some(TimeFrame::M5), true);
    session.daily.extend(sessions().into_iter().map(|b| Bar {
        instrument: inst("MSFT"),
        ..b
    }));
    let built = |symbol: &str| {
        let own = all.iter().filter(|b| b.instrument == inst(symbol)).cloned();
        TimeFrame::M5.build(own.collect(), KNOWN).unwrap()
    };
    let (busy, quiet) = (built(AAPL), built("MSFT"));
    assert!(quiet.len() + 10 < busy.len());
    let bars = [busy.clone(), quiet].concat();
    let spec: stockwise_engine::TomlStrategySpec = toml::from_str(text).unwrap();
    let spec = spec.with_symbols(&[inst(AAPL), inst("MSFT")]);
    let build = || spec.clone().build().unwrap();
    let db = Db::new("quiet-share");
    let said = session
        .run(&db, build(), soon(&busy, 4), soon(&busy, 70))
        .await;
    let late: Vec<_> = said.iter().filter(|s| s.contains("not sent")).collect();
    assert!(late.is_empty(), "{late:#?}");
    let decided = |side: Side| {
        let word = if side == Side::Buy { ": BUY" } else { ": SELL" };
        said.iter().filter(|s| s.contains(word)).count()
    };
    // Every signal of the backtest from the start on, and no other.
    let events = bars.iter().filter(|b| {
        b.close_ts_ns > soon(&busy, 4) && b.close_ts_ns <= soon(&busy, 70) - 2 * MINUTE_NS
    });
    let mut events: Vec<_> = events.cloned().map(MarketEvent::Bar).collect();
    events.sort_by_key(MarketEvent::ts_ns);
    let cfg = ReplayConfig {
        initial_cash: Money::new(dec!(100000), Currency::USD),
        cost_model: CostModel::none(),
        risk_limits: limits(),
        allow_short: false,
        fill_timing: FillTiming::NextOpen,
        fill_model: stockwise_engine::FillModel::Fixed,
        dividends: Default::default(),
    };
    let tested = run_replay(build().as_mut(), &events, &cfg).unwrap();
    let of = |side: Side| {
        let filled = tested.fills.iter().filter(|f| f.side == side).count();
        filled + tested.open_orders.iter().filter(|o| o.side == side).count()
    };
    assert!(of(Side::Sell) > 5, "{}", of(Side::Sell));
    assert_eq!(decided(Side::Sell), of(Side::Sell), "{said:#?}");
    assert_eq!(decided(Side::Buy), of(Side::Buy), "{said:#?}");
}
