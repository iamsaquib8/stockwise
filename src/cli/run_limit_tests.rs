//! Indian shares locked at their price limit: `run` that stays on, `run --once` and the backtest do the same.

use super::*;

/// Buys whenever it holds nothing, and sells at the next open.
const IN_AND_OUT: &str = "name='each'\nkind='rules'\norder_qty='1'\nentry=['close > 0']\n\
                          exit=['close > 100000']\nexit_after_bars=1";

fn in_and_out() -> Box<dyn Strategy> {
    from_file(IN_AND_OUT, &[RELIANCE])
}

/// Days in India that go up and down a little, except for the ones given with their open and close.
pub(in super::super) fn days_with(special: &[(usize, Decimal, Decimal)]) -> Vec<Bar> {
    let mut days = indian_days(18);
    for (n, bar) in days.iter_mut().enumerate() {
        let usual = Decimal::from(100 + n % 2);
        let special = special.iter().find(|(day, ..)| *day == n);
        let (open, close) = special.map_or((usual, usual + dec!(0.5)), |s| (s.1, s.2));
        (bar.open, bar.close) = (px(open), px(close));
        (bar.high, bar.low) = (px(open.max(close)), px(open.min(close)));
    }
    days
}

/// The close before is 101.50 or 100.50.
pub(in super::super) fn locked_days() -> Vec<Bar> {
    days_with(&[
        // Up 5% and locked, and up 5% at the open only.
        (8, dec!(106.57), dec!(106.57)),
        (9, dec!(111.89), dec!(108)),
        // Down 10% twice, and then down at the open only.
        (12, dec!(91.35), dec!(91.35)),
        (13, dec!(82.22), dec!(82.22)),
        (14, dec!(74), dec!(80)),
    ])
}

#[tokio::test(start_paused = true)]
async fn locked_days_trade_alike_in_run_once_a_run_that_stayed_on_and_the_backtest() {
    let mut sides = BTreeSet::new();
    // From two starts, so that a buy meets a limit and a sale does.
    for first in [6, 7] {
        sides.extend(all_alike("each", in_and_out, &locked_days(), first, 6).await);
    }
    assert_eq!(sides.len(), 2, "a buy and a sale");
}

/// Bought at 100 or 101, down 6% on day 11, and then locked for two days.
#[tokio::test(start_paused = true)]
async fn a_stop_loss_waits_alike_at_the_lower_limit() {
    let days = days_with(&[
        (11, dec!(100), dec!(94)),
        (12, dec!(84.60), dec!(84.60)),
        (13, dec!(76.14), dec!(76.14)),
        (14, dec!(80), dec!(79)),
    ]);
    let stop: Build = || {
        from_file(
            "name='stop'\nkind='rules'\norder_qty='1'\nentry=['close > open']\nexit=['close < 1']\n\
             stop_loss_pct='5'\nwait_after_exit=9",
            &[RELIANCE],
        )
    };
    let sides = all_alike("stop", stop, &days, 7, 2).await;
    assert_eq!(sides, BTreeSet::from([false]), "only the sale");
}

/// The trades of the backtest are at least `least`, and the other two make the same ones. Returns for each order that
/// met a locked day whether it is a buy.
async fn all_alike(
    tag: &str,
    build: Build,
    days: &[Bar],
    first: usize,
    least: usize,
) -> BTreeSet<bool> {
    let events: Vec<_> = days.iter().cloned().map(MarketEvent::Bar).collect();
    let cfg = ReplayConfig {
        initial_cash: Money::new(dec!(100000), Currency::INR),
        cost_model: CostModel::for_instrument(&inst(RELIANCE)),
        risk_limits: limits(),
        allow_short: false,
        fill_timing: FillTiming::NextOpen,
        fill_model: stockwise_engine::FillModel::default(),
        dividends: Default::default(),
    };
    let (earlier, tested) = events.split_at(first);
    let tested = run_replay_after(build().as_mut(), earlier, tested, &cfg).unwrap();
    let want = trades(&tested.fills, days);
    assert!(want.len() >= least, "{want:?}");

    let evening = |n: usize| days[n].close_ts_ns + 40 * MINUTE_NS;
    let mut on = session(days, false);
    let tag = format!("limits-{tag}-{first}");
    let (from, to) = (days[first].close_ts_ns - MINUTE_NS, evening(17));
    let stayed = stayed_on(&tag, &mut on, build, from, to).await;
    assert_eq!(stayed, want, "stayed on from {first}");

    let db = Db::new(&format!("once-{tag}"));
    let mut once = session(days, false);
    let at: Vec<_> = (first..18).map(evening).collect();
    let said = starts(&mut once, &db, build, &at).await;
    assert_eq!(trades(&db.fills(), days), want, "{said:#?}");
    // Each order that met such a day is named with what happens to it.
    for locked in &tested.volume.locked {
        let (limit, then) = match locked.side {
            Side::Buy => ("upper limit, where nobody sold", "was cancelled"),
            Side::Sell => ("lower limit, where nobody bought", "goes on"),
        };
        let told = |s: &&String| s.contains(limit) && s.contains(then);
        assert!(said.iter().any(|s| told(&s)), "{limit}: {said:#?}");
    }
    tested
        .volume
        .locked
        .iter()
        .map(|l| l.side == Side::Buy)
        .collect()
}
