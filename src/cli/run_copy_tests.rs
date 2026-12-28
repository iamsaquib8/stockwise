//! `run --once` goes on from a copy of the data that was taken at any moment.

use super::*;
use crate::cli::data_copy::{Draft, Places};

/// When the copy is taken, seen from the start of an evening.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Moment {
    Before,
    /// The notes are copied, then a whole start runs, and then the account is copied.
    Around,
    After,
}

fn places(db: &Db) -> Places {
    Places {
        account: db.0.join("paper.db"),
        others: Vec::new(),
        signals: db.0.join("signals.db"),
        holdings: None,
        settings: None,
        vault: db.0.join("vault"),
    }
}

/// Trades and messages of the evenings from `n` on, with the copy taken at `moment` of evening `n`.
async fn from_a_copy(
    (tag, build, basket): (&str, Build, bool),
    (bars, at): (&[Bar], &[i64]),
    n: usize,
    moment: Moment,
) -> (Vec<Trade>, Vec<String>, usize) {
    let db = Db::new(&format!("copied-{tag}"));
    let copied = Db::new(&format!("copy-{tag}"));
    let mut once = session(bars, basket);
    starts(&mut once, &db, build, &at[..n]).await;
    if moment == Moment::After {
        starts(&mut once, &db, build, &at[n..=n]).await;
    }
    let from = places(&db);
    let mut draft = Draft::begin(&copied.0, &from).unwrap();
    draft.notes(&from).unwrap();
    if moment == Moment::Around {
        starts(&mut once, &db, build, &at[n..=n]).await;
    }
    draft.accounts(&from).unwrap();
    draft.finish().unwrap();
    // The timer comes again in the same evening, so a day that is lost or decided on twice shows.
    let said = starts(&mut once, &copied, build, &at[n..]).await;
    let orders = copied.open().orders_after(0).unwrap().len();
    (trades(&copied.fills(), bars), said, orders)
}

async fn no_day_is_lost_or_traded_twice(tag: &str, build: Build, two: bool) {
    let days = days_with_holidays(24);
    let bars = if two {
        with_second(&days)
    } else {
        days.clone()
    };
    let mut at = every_evening(&days);
    at.push(after(&days, days.len() - 1));
    let whole = Db::new(&format!("whole-{tag}"));
    let mut once = session(&bars, false);
    starts(&mut once, &whole, build, &at).await;
    let want = trades(&whole.fills(), &bars);
    let orders = whole.open().orders_after(0).unwrap().len();
    assert!(want.len() > 5, "{want:?}");
    for n in 3..9 {
        for moment in [Moment::Before, Moment::Around, Moment::After] {
            let made = from_a_copy((tag, build, false), (&bars, &at), n, moment).await;
            let (got, said, placed) = made;
            assert_eq!(got, want, "{moment:?} {n}: {said:#?}");
            assert_eq!(placed, orders, "{moment:?} {n}: {said:#?}");
            assert_eq!(count(&said, "missed"), 0, "{moment:?} {n}: {said:#?}");
            assert_eq!(count(&said, "another paper account"), 0, "{said:#?}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_strategy_that_trades_every_day_goes_on_from_a_copy() {
    no_day_is_lost_or_traded_twice("each", always_in_and_out, false).await;
}

#[tokio::test(start_paused = true)]
async fn a_strategy_with_sized_buys_of_two_shares_goes_on_from_a_copy() {
    no_day_is_lost_or_traded_twice("two", sized, true).await;
}

/// A basket whose notes are older than the account is brought to its weights again, as after a start that was
/// interrupted. It does not place the orders of one day twice.
#[tokio::test(start_paused = true)]
async fn a_basket_goes_on_from_a_copy() {
    let days = days_with_holidays(24);
    let bars = with_second(&days);
    let at = every_evening(&days);
    let whole = Db::new("whole-basket");
    let mut once = session(&bars, true);
    starts(&mut once, &whole, weekly, &at).await;
    let want = trades(&whole.fills(), &bars);
    for n in 3..9 {
        for moment in [Moment::Before, Moment::Around, Moment::After] {
            let made = from_a_copy(("basket", weekly, true), (&bars, &at), n, moment).await;
            let (got, said, _) = made;
            if moment == Moment::Around {
                let mut each: Vec<_> = got.iter().map(|t| (t.0, t.1, t.3)).collect();
                let all = each.len();
                each.dedup();
                assert_eq!(each.len(), all, "{n}: {got:?}");
            } else {
                assert_eq!(got, want, "{moment:?} {n}: {said:#?}");
            }
            assert_eq!(count(&said, "missed"), 0, "{moment:?} {n}: {said:#?}");
        }
    }
}

/// Why the order matters: with the account first, the notes name a day whose orders the copy does not have.
#[tokio::test(start_paused = true)]
async fn the_account_first_would_lose_a_day() {
    let days = us_days(16);
    let at = every_evening(&days);
    let (db, copied) = (Db::new("wrong-order"), Db::new("wrong-order-copy"));
    let mut once = session(&days, false);
    starts(&mut once, &db, always_in_and_out, &at[..3]).await;
    let from = places(&db);
    let mut draft = Draft::begin(&copied.0, &from).unwrap();
    draft.accounts(&from).unwrap();
    starts(&mut once, &db, always_in_and_out, &at[3..4]).await;
    draft.notes(&from).unwrap();
    draft.finish().unwrap();
    let said = starts(&mut once, &copied, always_in_and_out, &at[3..4]).await;
    assert_eq!(count(&said, "another paper account"), 1, "{said:#?}");
}

/// The command saves the pause before it cancels. A copy in the middle of that can have both or only the pause,
/// but never an account without the orders and no word of the pause.
#[test]
fn a_copy_never_has_the_cancelled_orders_without_the_pause() {
    let (db, copied) = (Db::new("copy-pause"), Db::new("copy-pause-copy"));
    db.open();
    let from = places(&db);
    let mut draft = Draft::begin(&copied.0, &from).unwrap();
    draft.notes(&from).unwrap();
    db.pauses().pause("sma", 1).unwrap();
    draft.accounts(&from).unwrap();
    draft.finish().unwrap();
    assert!(copied.pauses().look("sma").0.is_some());
}
