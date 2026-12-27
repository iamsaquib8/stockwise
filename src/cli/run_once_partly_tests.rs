//! Baskets with a share so thin that an order needs several days: `run --once` tells the strategy of each part
//! once, and what the volume left of a buy is tried again, as in a `run` that stayed on.

use super::*;

/// 16 shares of AAPL are a target weight, and a tenth of what is traded on a day are 2.
const THIN: Decimal = dec!(20);

fn held_in_march(drift: &str) -> Box<dyn Strategy> {
    let text = format!(
        "name='partly'\nkind='rebalance'\nevery='month'\nmin_trade='0.1%'\n{drift}\n\
         hold_if=['close > sma(3)']\n[weights]\nAAPL='15%'\nMSFT='15%'\n"
    );
    from_file(&text, &[AAPL, "MSFT"])
}

/// AAPL rises in March and falls in April, so the first of April sells it. MSFT moves up and down, so that its
/// weight has to be corrected with what the sale brings.
fn bars_of(days: &[Bar]) -> Vec<Bar> {
    let path = |price: &dyn Fn(i64) -> i64| -> Vec<_> {
        let each = (0..).take(days.len());
        each.map(|n| (price(n - 1), price(n))).collect()
    };
    let aapl = path(&|n| {
        if n < 20 {
            900 + 2 * n
        } else {
            940 - 6 * (n - 20)
        }
    });
    let msft = path(&|n| if n < 23 { 500 + n } else { 523 - 9 * (n - 23) });
    let mut thin = priced(AAPL, days, &aapl, 0);
    for bar in &mut thin {
        bar.volume = THIN;
    }
    thin.extend(priced("MSFT", days, &msft, 0));
    thin
}

/// What the strategy believes is left of its order in AAPL, and what the account says.
fn left(db: &Db) -> (Option<Decimal>, Option<Decimal>) {
    let saved = kept(db);
    let strategies = saved["strategies"].as_object().unwrap();
    let state = &strategies.values().next().unwrap()["state"];
    let pending = state["pending"]["AUTO:AAPL"]["left"].as_str();
    let open = db.open().open_orders().unwrap();
    let open = open.iter().find(|o| o.instrument == inst(AAPL));
    (
        pending.map(|left| left.parse().unwrap()),
        open.map(|o| o.qty.as_decimal()),
    )
}

async fn trades_a_thin_share_like_a_run_that_stayed_on(tag: &str, build: Build) {
    let days = us_days(34);
    let bars = bars_of(&days);
    let last = days.len() - 1;
    let from = days[5].close_ts_ns - MINUTE_NS;
    let mut on = session(&bars, true);
    let want = stayed_on(tag, &mut on, build, from, after(&days, last)).await;
    let parts = |side: Side| {
        let of_two = |t: &&Trade| t.1 == side && t.2.as_decimal() == dec!(2);
        want.iter().filter(of_two).count()
    };
    assert!(parts(Side::Buy) >= 5 && parts(Side::Sell) >= 5, "{want:#?}");

    for killed in [false, true] {
        let db = Db::new(&format!("once-{tag}-{killed}"));
        let mut once = session(&bars, true);
        for at_ns in (5..=last).map(|n| after(&days, n)) {
            let before = db.0.join("run-days").exists().then(|| kept(&db));
            let placed = db.open().open_orders().unwrap().len();
            let mut said = starts(&mut once, &db, build, &[at_ns]).await;
            // Stopped after the fills were booked, on an evening without a new order.
            let orders = said.iter().any(|s| s.contains("waits for the next price"));
            if let Some(before) = before.filter(|_| killed && !orders && placed > 0) {
                interrupt(&db, &before);
                said.extend(starts(&mut once, &db, build, &[at_ns + MINUTE_NS]).await);
            }
            let (believed, open) = left(&db);
            assert_eq!(believed, open, "{tag} {killed}: {said:#?}");
        }
        assert_eq!(trades(&db.fills(), &bars), want, "{tag} {killed}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_basket_trades_a_thin_share_like_a_run_that_stayed_on() {
    trades_a_thin_share_like_a_run_that_stayed_on("thin", || held_in_march("")).await;
}

#[tokio::test(start_paused = true)]
async fn a_basket_with_drift_trades_a_thin_share_like_a_run_that_stayed_on() {
    trades_a_thin_share_like_a_run_that_stayed_on("thin-drift", || held_in_march("drift='4%'"))
        .await;
}

const WEEK: &str =
    "kind='rebalance'\nevery='week'\nmin_trade='0.1%'\nhold_if=['close > sma(3)']\n[weights]\n";

fn thin_week() -> Box<dyn Strategy> {
    let text = format!("name='week'\n{WEEK}AAPL='15%'\nMSFT='15%'\n");
    from_file(&text, &[AAPL, "MSFT"])
}

/// Nearly all of the cash, so that a jump at the open leaves too little of it.
fn all_in() -> Box<dyn Strategy> {
    let text = format!("name='all'\n{WEEK}AAPL='48%'\nMSFT='48%'\n");
    from_file(&text, &[AAPL, "MSFT"])
}

/// Two shares that fill at the same open can be booked in either order.
fn in_order(mut trades: Vec<Trade>) -> Vec<Trade> {
    trades.sort_by_key(|t| (t.0, t.3.as_decimal()));
    trades
}

/// The trades of a backtest, which a `run` that stays on and one start a day have to make to the last share.
/// Also what the starts said. The conditions need the first week, so that all three begin on day 5.
async fn three_ways(
    tag: &str,
    build: Build,
    days: &[Bar],
    bars: &[Bar],
    cash: Decimal,
) -> (Vec<Trade>, Vec<String>) {
    let mut on = session(bars, true);
    on.poll_secs = Some(601);
    let both = both_ways_with(&format!("{tag}-on"), build, days, on, cash).await;
    let [tested, ran] = both.map(in_order);
    assert_eq!(ran, tested, "{tag}: `run` that stayed on");

    let db = Db::new(&format!("{tag}-once"));
    let cash = Money::new(cash, Currency::USD);
    db.open().ensure_currency_cash(cash).unwrap();
    let mut once = session(bars, true);
    let at: Vec<_> = (5..days.len()).map(|n| after(days, n)).collect();
    let said = starts(&mut once, &db, build, &at).await;
    assert_eq!(
        in_order(trades(&db.fills(), bars)),
        tested,
        "{tag}: {said:#?}"
    );
    (tested, said)
}

/// AAPL as thin as above at `aapl(n)` after day `n`, and MSFT, of which there is enough.
fn thin_and_not(days: &[Bar], aapl: &dyn Fn(i64) -> i64) -> Vec<Bar> {
    let path = |price: &dyn Fn(i64) -> i64| -> Vec<_> {
        let each = (0..).take(days.len());
        each.map(|n| (price(n - 1), price(n))).collect()
    };
    let mut bars = priced(AAPL, days, &path(aapl), 0);
    for bar in &mut bars {
        bar.volume = THIN;
    }
    // Up and down, so that its own weight has to be corrected too.
    bars.extend(priced("MSFT", days, &path(&|n| 100 + n + n % 7), 0));
    bars
}

/// What was held of AAPL after each of its trades. MSFT costs less than 200.
fn held_after(trades: &[Trade]) -> Vec<Decimal> {
    let own = trades.iter().filter(|t| t.3.as_decimal() > dec!(500));
    let each = own.scan(Decimal::ZERO, |held, t| {
        *held += match t.1 {
            Side::Buy => t.2.as_decimal(),
            Side::Sell => -t.2.as_decimal(),
        };
        Some(*held)
    });
    each.collect()
}

#[tokio::test(start_paused = true)]
async fn a_thin_share_trades_the_same_in_all_three() {
    let days = us_days(30);
    let price = |n| {
        if n < 19 {
            900 + 2 * n
        } else {
            936 - 6 * (n - 18)
        }
    };
    let bars = thin_and_not(&days, &price);
    let (tested, _) = three_ways("thin-week", thin_week, &days, &bars, dec!(100000)).await;
    let held = held_after(&tested);
    // Bought two a day up to the target, then sold two a day.
    assert!(held.iter().max() >= Some(&dec!(14)), "{held:?}");
    assert!(held.len() >= 12 && held.last() < Some(&dec!(8)), "{held:?}");
}

/// Ten of the 16 shares are bought when the price jumps, and the next rebalance wants fewer.
#[tokio::test(start_paused = true)]
async fn the_rest_of_a_buy_follows_a_target_that_changed() {
    for (jump, wanted) in [(1250, dec!(12)), (2000, dec!(8))] {
        let days = us_days(20);
        let bars = thin_and_not(&days, &|n| if n < 10 { 900 + 2 * n } else { jump + n });
        let tag = format!("target-{jump}");
        let (tested, _) = three_ways(&tag, thin_week, &days, &bars, dec!(100000)).await;
        let held = held_after(&tested);
        assert_eq!(held[..5], [2, 4, 6, 8, 10].map(Decimal::from), "{jump}");
        assert_eq!(held.last(), Some(&wanted), "{jump}: {held:?}");
        assert_eq!(held.iter().max(), Some(&wanted.max(dec!(10))), "{held:?}");
    }
}

/// Both are bought at an open far above the close they were decided on. What the cash does not pay for stays
/// refused: a share that got a part is not tried again in that week, and one that got none has nothing to buy
/// it with.
#[tokio::test(start_paused = true)]
async fn a_buy_that_the_cash_does_not_pay_for_is_not_tried_every_day() {
    for (jump, second) in [(150, true), (230, false)] {
        let days = us_days(10);
        let prices: Vec<_> = (0..10)
            .map(|n| {
                if n < 6 {
                    (99 + n, 100 + n)
                } else {
                    (jump + n - 6, jump + n - 5)
                }
            })
            .collect();
        let mut bars = priced(AAPL, &days, &prices, 0);
        bars.extend(priced("MSFT", &days, &prices, 0));
        let tag = format!("cash-{jump}");
        let (tested, said) = three_ways(&tag, all_in, &days, &bars, dec!(30000)).await;
        assert_eq!(tested.len(), 1 + usize::from(second), "{tested:?}");
        for share in ["AAPL", "MSFT"] {
            let asked = format!("AUTO:{share} at market, waits for the next price");
            let times: usize = said.iter().map(|s| s.matches(&asked).count()).sum();
            assert_eq!(times, 1, "{share}: {said:#?}");
        }
    }
}

/// How a basket comes to begin again.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Again {
    /// `run --once` with other settings.
    Settings,
    /// `run` stays on for a day, after `run --once` and before the next one.
    RunSince,
    /// `run` stays on, is stopped and starts again.
    Restart,
}

/// The price jumps, and nine of 16 shares are sold two a day. In the middle of that the basket begins again and does
/// not know of the sale that waits. The account ends the second one.
#[tokio::test(start_paused = true)]
async fn a_basket_that_begins_again_does_not_sell_twice() {
    for again in [Again::Settings, Again::RunSince, Again::Restart] {
        let days = us_days(20);
        let bars = thin_and_not(&days, &|n| if n < 15 { 900 + 2 * n } else { 2500 + n });
        let db = Db::new(&format!("begins-again-{again:?}"));
        let mut once = session(&bars, true);
        let mut on = session(&bars, true);
        (on.poll_secs, on.keeps_days) = (Some(601), true);
        let evenings = |from: usize, to: usize| (from..=to).map(|n| after(&days, n)).collect();
        let first: Vec<_> = evenings(5, 16);
        let last: Vec<_> = evenings(18, 19);
        let mut said = Vec::new();
        if again == Again::Restart {
            said.extend(
                on.run(&db, thin_week(), after(&days, 4), after(&days, 16))
                    .await,
            );
        } else {
            said.extend(starts(&mut once, &db, thin_week, &first).await);
        }
        let waits = |side| {
            let open = db.open().open_orders().unwrap();
            let own = open.into_iter().filter(|o| o.instrument == inst(AAPL));
            own.filter(|o| o.side == side).count()
        };
        assert_eq!(waits(Side::Sell), 1, "{again:?}: {said:#?}");
        if again == Again::Settings {
            once.label = "other";
            said.extend(starts(&mut once, &db, thin_week, &evenings(17, 17)).await);
        } else {
            let (from, to) = (after(&days, 16) + MINUTE_NS, after(&days, 17));
            said.extend(on.run(&db, thin_week(), from, to).await);
        }
        assert_eq!(waits(Side::Sell), 1, "{again:?}: {said:#?}");
        said.extend(starts(&mut once, &db, thin_week, &last).await);
        assert!(waits(Side::Sell) <= 1, "{again:?}: {said:#?}");
        let held = held_after(&trades(&db.fills(), &bars));
        assert_eq!(held.iter().max(), Some(&dec!(16)), "{again:?}: {held:?}");
        assert!(
            held[8..].iter().all(|h| *h >= dec!(7)),
            "{again:?}: {held:?}"
        );
    }
}
