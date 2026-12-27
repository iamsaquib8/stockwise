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
