//! Which part of the dividends that a paper account booked belongs to the orders of one strategy. The account books one
//! amount for each share and day, whoever bought the shares.

use anyhow::{Context, Result};
use rust_decimal::Decimal;
use stockwise_engine::PaperDividendRecord;
use stockwise_types::{Currency, Fill, Side};
use stockwise_venues::history::DAY_NS;

const TOO_LARGE: &str = "the dividends of the paper account are too large";

/// The dividends in `currency` that the account did not have yet at `ts_ns`. The cash of today has all of them in it, so
/// they are taken out of what it had then. One can be booked weeks after its ex-date.
pub(super) fn paid_since(
    paid: &[PaperDividendRecord],
    currency: Currency,
    ts_ns: i64,
) -> Result<Decimal> {
    let mut later =
        (paid.iter()).filter(|d| d.currency == currency && d.ex_ns.max(d.booked_ns) >= ts_ns);
    later
        .try_fold(Decimal::ZERO, |sum, d| sum.checked_add(d.cash))
        .context(TOO_LARGE)
}

/// The part of `paid` for the shares that the orders in `own` had bought and still held. `fills` are all of the account.
///
/// A strategy sells its own shares first, and somebody else sells those of the strategy last.
pub(super) fn own_part(
    paid: &PaperDividendRecord,
    fills: &[Fill],
    own: impl Fn(&str) -> bool,
) -> Result<Decimal> {
    // As when it was booked: what was bought on the day itself gets nothing, and what was sold then still does.
    // Note: `Fill` carries only `ts_ns` (not `booked_ns`), so this cannot match `#713`'s `COALESCE(booked_ns, ts_ns)`.
    let day_ns = paid.ex_ns.div_euclid(DAY_NS) * DAY_NS;
    let id = paid.instrument.canonical();
    let mut before: Vec<&Fill> = (fills.iter())
        .filter(|f| f.ts_ns < day_ns && f.instrument.canonical() == id)
        .collect();
    before.sort_by_key(|f| f.ts_ns);
    let (mut held, mut all) = (Decimal::ZERO, Decimal::ZERO);
    for fill in before {
        let qty = fill.fill_qty.as_decimal();
        let signed = fill.side.sign().checked_mul(qty).context(TOO_LARGE)?;
        all = all.checked_add(signed).context(TOO_LARGE)?;
        held = match (own(&fill.client_order_id), fill.side) {
            (true, Side::Buy) => held.checked_add(qty).context(TOO_LARGE)?,
            (true, Side::Sell) => held.checked_sub(qty).context(TOO_LARGE)?.max(Decimal::ZERO),
            // They sell those of the strategy last. What it buys itself is its own, also while the account is short.
            (false, _) => held.min(all.max(Decimal::ZERO)),
        };
    }
    if all <= Decimal::ZERO || held <= Decimal::ZERO {
        return Ok(Decimal::ZERO);
    }
    let held = held.min(all);
    // All of it is the booked amount, to the last digit.
    if held == all {
        return Ok(paid.cash);
    }
    // By parts, because after a split the fills are in new shares and the booked number is in old ones.
    let part = paid.cash.checked_mul(held);
    part.and_then(|part| part.checked_div(all))
        .context(TOO_LARGE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use stockwise_types::{Money, Price, Qty};

    const EX_DAY: i64 = 20_010;

    /// `a` is the strategy. The day is counted from 1970.
    fn fill(who: &str, side: Side, qty: i64, day: i64) -> Fill {
        Fill {
            client_order_id: who.into(),
            venue_order_id: "paper".into(),
            instrument: "AAPL".parse().unwrap(),
            side,
            fill_price: Price::try_new(dec!(100)).unwrap(),
            fill_qty: Qty::new(qty.into()),
            fee: Money::new(dec!(0), Currency::USD),
            ts_ns: day * DAY_NS + DAY_NS / 2,
        }
    }

    /// The part of `a` in a dividend of `cash` for all shares.
    fn part_of(cash: Decimal, fills: &[Fill]) -> Decimal {
        let paid = PaperDividendRecord {
            instrument: "AAPL".parse().unwrap(),
            ex_ns: EX_DAY * DAY_NS + DAY_NS / 2,
            qty: dec!(1),
            amount: cash,
            cash,
            currency: Currency::USD,
            booked_ns: EX_DAY * DAY_NS + DAY_NS / 2,
        };
        own_part(&paid, fills, |id| id == "a").unwrap()
    }

    /// The part of `a` in a dividend of 60 for all shares.
    fn part(fills: &[Fill]) -> Decimal {
        part_of(dec!(60), fills)
    }

    #[test]
    fn what_was_booked_later_was_not_there_yet() {
        let paid = |ex_day: i64, booked_day: i64, currency| PaperDividendRecord {
            instrument: "AAPL".parse().unwrap(),
            ex_ns: ex_day * DAY_NS,
            qty: dec!(1),
            amount: dec!(5),
            cash: dec!(5),
            currency,
            booked_ns: booked_day * DAY_NS,
        };
        let all = [
            paid(10, 10, Currency::USD),
            paid(11, 30, Currency::USD),
            paid(25, 25, Currency::USD),
            paid(25, 25, Currency::INR),
        ];
        let since = |day: i64| paid_since(&all, Currency::USD, day * DAY_NS).unwrap();
        assert_eq!(
            (since(5), since(20), since(31)),
            (dec!(15), dec!(10), dec!(0))
        );
    }

    #[test]
    fn each_holder_gets_the_part_of_its_shares() {
        use Side::{Buy, Sell};
        let a = fill("a", Buy, 10, EX_DAY - 5);
        assert_eq!(part(std::slice::from_ref(&a)), dec!(60));
        assert_eq!(part(&[a.clone(), fill("b", Buy, 20, EX_DAY - 4)]), dec!(20));
        assert_eq!(part(&[fill("b", Buy, 20, EX_DAY - 4)]), dec!(0));
        // On the day itself it is too late to buy, and a sale comes too late to lose it.
        assert_eq!(part(&[a.clone(), fill("b", Buy, 20, EX_DAY)]), dec!(60));
        assert_eq!(part(&[a.clone(), fill("a", Sell, 10, EX_DAY)]), dec!(60));
        assert_eq!(part(&[fill("a", Buy, 10, EX_DAY)]), dec!(0));
        // Booked late, and of an earlier day.
        assert_eq!(part(&[fill("a", Sell, 10, EX_DAY - 1), a.clone()]), dec!(0));
    }

    #[test]
    fn shares_that_somebody_else_sold_get_nothing() {
        use Side::{Buy, Sell};
        let a = fill("a", Buy, 10, EX_DAY - 5);
        assert_eq!(part(&[a.clone(), fill("b", Sell, 10, EX_DAY - 4)]), dec!(0));
        // 4 of 10 are gone, and who sold them then bought 4 for itself.
        let sold = fill("b", Sell, 4, EX_DAY - 4);
        let again = fill("b", Buy, 4, EX_DAY - 3);
        assert_eq!(part(&[a.clone(), sold, again]), dec!(36));
        // Its own shares go first.
        let both = [
            a.clone(),
            fill("b", Buy, 5, EX_DAY - 4),
            fill("b", Sell, 5, EX_DAY - 3),
        ];
        assert_eq!(part(&both), dec!(60));
        // The strategy sells all that the account holds, and what it buys later is its own again.
        let all = [
            fill("b", Buy, 5, EX_DAY - 6),
            a,
            fill("a", Sell, 15, EX_DAY - 4),
            fill("b", Buy, 20, EX_DAY - 3),
            fill("a", Buy, 10, EX_DAY - 2),
        ];
        assert_eq!(part(&all), dec!(20));
    }

    #[test]
    fn manual_short_does_not_misallocate_dividends() {
        use Side::{Buy, Sell};
        // Manual short 10 + strategy buy 5 => net short 5, booked cash -10 => strategy gets 0.
        let net_short = [
            fill("b", Sell, 10, EX_DAY - 5),
            fill("a", Buy, 5, EX_DAY - 4),
        ];
        assert_eq!(part_of(dec!(-10), &net_short), dec!(0));
        // Manual short 10 + strategy buy 12 => net long 2, booked cash +4 => capped at booked cash.
        let net_long = [
            fill("b", Sell, 10, EX_DAY - 5),
            fill("a", Buy, 12, EX_DAY - 4),
        ];
        assert_eq!(part_of(dec!(4), &net_long), dec!(4));
        // Manual short 10 + strategy buy 5 + manual cover 10 => net long 5, which are those of the strategy.
        let covered = [
            fill("b", Sell, 10, EX_DAY - 5),
            fill("a", Buy, 5, EX_DAY - 4),
            fill("b", Buy, 10, EX_DAY - 3),
        ];
        assert_eq!(part_of(dec!(10), &covered), dec!(10));
    }
}
