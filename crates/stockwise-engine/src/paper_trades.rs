//! Round trips of the paper account: what was bought and sold again, and what that earned.
//!
//! The fills are run through the same [`Position`] as in the account, so a round trip earns exactly what the
//! account booked for it. They are in the shares that trade now, see [`crate::paper_splits`].

use crate::error::EngineError;
use crate::paper::{PaperBackplane, load_fills};
use rust_decimal::Decimal;
use std::collections::{BTreeMap, BTreeSet};
use stockwise_types::{Currency, Fill, InstrumentId, Position, Side};

/// How far a [`RoundTrip`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TripState {
    /// Nothing of it is held any more.
    Closed,
    /// The part that was closed of a position that is still open.
    PartClosed,
    /// What is still held.
    Open,
}

/// From the first trade of a position to the one after which nothing was held, or what there is of it.
#[derive(Debug, Clone, PartialEq)]
pub struct RoundTrip {
    pub instrument: InstrumentId,
    pub currency: Currency,
    /// The side it began with: a sell for a short position.
    pub side: Side,
    pub state: TripState,
    /// Time of the first trade.
    pub first_ns: i64,
    /// Time of the last trade that closed some of it. `None` for [`TripState::Open`].
    pub last_ns: Option<i64>,
    /// How many shares this row is about.
    pub qty: Decimal,
    /// What they cost, or brought for a short position, before charges.
    pub entry_value: Decimal,
    /// What closing them brought or cost, before charges.
    pub exit_value: Option<Decimal>,
    /// Charges of both sides.
    pub charges: Decimal,
    /// After charges, as the account booked it.
    pub result: Option<Decimal>,
    /// Every order that filled in this position, also in the other row of one that is partly closed.
    pub order_ids: BTreeSet<String>,
}

impl RoundTrip {
    /// Average price of the first side.
    #[must_use]
    pub fn entry_price(&self) -> Option<Decimal> {
        self.entry_value.checked_div(self.qty)
    }

    /// Average price of the other side.
    #[must_use]
    pub fn exit_price(&self) -> Option<Decimal> {
        self.exit_value?.checked_div(self.qty)
    }

    /// The result in percent of [`Self::entry_value`].
    #[must_use]
    pub fn result_pct(&self) -> Option<Decimal> {
        self.result?
            .checked_mul(Decimal::ONE_HUNDRED)?
            .checked_div(self.entry_value)
    }
}

/// Quantity, value and opening charges of the lots of one sign.
#[derive(Debug, Clone, Copy, Default)]
struct Held {
    qty: Decimal,
    value: Decimal,
    fees: Decimal,
}

fn overflow() -> EngineError {
    EngineError::Overflow("round trip")
}

fn plus(a: Decimal, b: Decimal) -> Result<Decimal, EngineError> {
    a.checked_add(b).ok_or_else(overflow)
}

impl Held {
    /// The lots of `position` that `side` opened.
    fn of(position: &Position, side: Side) -> Result<Self, EngineError> {
        let mut held = Self::default();
        for lot in &position.lots {
            let qty = lot.qty.as_decimal() * side.sign();
            if qty > Decimal::ZERO {
                let value = qty.checked_mul(lot.unit_cost.as_decimal());
                held.qty = plus(held.qty, qty)?;
                held.value = plus(held.value, value.ok_or_else(overflow)?)?;
                held.fees = plus(held.fees, lot.fee)?;
            }
        }
        Ok(held)
    }
}

/// A position that is open while the fills are read.
struct Running {
    position: Position,
    /// `None` while nothing is held.
    trip: Option<RoundTrip>,
}

fn begin(fill: &Fill, side: Side) -> RoundTrip {
    RoundTrip {
        instrument: fill.instrument.clone(),
        currency: fill.fee.currency,
        side,
        state: TripState::Closed,
        first_ns: fill.ts_ns,
        last_ns: None,
        qty: Decimal::ZERO,
        entry_value: Decimal::ZERO,
        exit_value: None,
        charges: Decimal::ZERO,
        result: None,
        order_ids: BTreeSet::from([fill.client_order_id.clone()]),
    }
}

impl Running {
    /// Book `fill`, and return the round trip that it ended.
    fn book(&mut self, fill: &Fill) -> Result<Option<RoundTrip>, EngineError> {
        let Some(mut trip) = self.trip.take() else {
            self.position.apply_fill(fill)?;
            self.trip = Some(begin(fill, fill.side));
            return Ok(None);
        };
        trip.order_ids.insert(fill.client_order_id.clone());
        if fill.side == trip.side {
            self.position.apply_fill(fill)?;
            // A late one can be booked after a newer one.
            trip.first_ns = trip.first_ns.min(fill.ts_ns);
            self.trip = Some(trip);
            return Ok(None);
        }

        let before = Held::of(&self.position, trip.side)?;
        let result = self.position.apply_fill(fill)?;
        let after = Held::of(&self.position, trip.side)?;
        // What the fill sold beyond the holding opens a position the other way.
        let turned = Held::of(&self.position, fill.side)?;
        let qty = before.qty - after.qty;
        let value = qty.checked_mul(fill.fill_price.as_decimal());
        let charges = plus(before.fees - after.fees, fill.fee.amount - turned.fees)?;
        trip.qty = plus(trip.qty, qty)?;
        trip.entry_value = plus(trip.entry_value, before.value - after.value)?;
        trip.exit_value = Some(plus(
            trip.exit_value.unwrap_or_default(),
            value.ok_or_else(overflow)?,
        )?);
        trip.charges = plus(trip.charges, charges)?;
        trip.result = Some(plus(trip.result.unwrap_or_default(), result)?);
        trip.last_ns = trip.last_ns.max(Some(fill.ts_ns));
        if !after.qty.is_zero() {
            self.trip = Some(trip);
            return Ok(None);
        }
        self.trip = (!turned.qty.is_zero()).then(|| begin(fill, fill.side));
        Ok(Some(trip))
    }

    /// The rows of a position that is still open.
    fn rest(self) -> Result<Vec<RoundTrip>, EngineError> {
        let Some(trip) = self.trip else {
            return Ok(Vec::new());
        };
        let held = Held::of(&self.position, trip.side)?;
        let left = self.position.lots.iter();
        let left = left.filter(|lot| !lot.qty.as_decimal().is_zero());
        let open = RoundTrip {
            state: TripState::Open,
            first_ns: left.map(|l| l.opened_ts_ns).min().unwrap_or(trip.first_ns),
            last_ns: None,
            qty: held.qty,
            entry_value: held.value,
            exit_value: None,
            charges: held.fees,
            result: None,
            ..trip.clone()
        };
        let closed = trip.result.is_some().then_some(RoundTrip {
            state: TripState::PartClosed,
            ..trip
        });
        Ok(closed.into_iter().chain([open]).collect())
    }
}

/// The round trips that `fills` make, in the order in which they were booked. Those that ended come first, by the
/// time of their last trade, then what is still held.
fn round_trips<'a>(
    fills: impl IntoIterator<Item = &'a Fill>,
) -> Result<Vec<RoundTrip>, EngineError> {
    let mut running: BTreeMap<InstrumentId, Running> = BTreeMap::new();
    let mut trips = Vec::new();
    for fill in fills {
        let currency = fill.fee.currency;
        let start = || Running {
            position: Position::new(fill.instrument.clone(), currency, Decimal::ONE),
            trip: None,
        };
        let now = running.entry(fill.instrument.clone()).or_insert_with(start);
        // As in the account: a share of which nothing is held can come back in another currency.
        if now.trip.is_none() && now.position.currency != currency {
            *now = start();
        }
        trips.extend(now.book(fill)?);
    }
    for now in running.into_values() {
        trips.extend(now.rest()?);
    }
    trips.sort_by_key(|t| (t.state == TripState::Open, t.last_ns, t.first_ns));
    Ok(trips)
}

impl PaperBackplane {
    /// Every round trip of the account and what is still held. The results of a share add up to
    /// [`Position::realized_pnl`].
    pub fn round_trips(&self) -> Result<Vec<RoundTrip>, EngineError> {
        round_trips(&self.all_fills()?)
    }

    /// Every fill in the order in which it was booked, in the shares that trade now.
    /// [`Self::recent_fills`] has them as they were made.
    pub fn all_fills(&self) -> Result<Vec<Fill>, EngineError> {
        let fills = load_fills(self.connection())?;
        Ok(fills.into_iter().map(|(_, fill, _)| fill).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::PortfolioLedger;
    use rust_decimal_macros::dec;
    use stockwise_types::{Money, Price, Qty};

    const DAY_NS: i64 = 86_400 * 1_000_000_000;

    fn fill(
        symbol: &str,
        (day, side, qty, price, fee): (i64, Side, Decimal, Decimal, Decimal),
        currency: Currency,
    ) -> Fill {
        Fill {
            client_order_id: format!("o{day}"),
            venue_order_id: format!("v{day}"),
            instrument: symbol.parse().unwrap(),
            side,
            fill_price: Price::try_new(price).unwrap(),
            fill_qty: Qty::new(qty),
            fee: Money::new(fee, currency),
            ts_ns: day * DAY_NS,
        }
    }

    fn infy(day: i64, side: Side, qty: Decimal, price: Decimal, fee: Decimal) -> Fill {
        fill("INFY.NS", (day, side, qty, price, fee), Currency::INR)
    }

    /// The account after the same fills, from 100,000 in each currency.
    fn account(fills: &[Fill]) -> PortfolioLedger {
        let mut ledger = PortfolioLedger::new();
        for currency in [Currency::INR, Currency::USD] {
            ledger.set_cash(Money::new(dec!(100000), currency));
        }
        for fill in fills {
            let currency = fill.fee.currency;
            ledger.apply_fill(fill, currency, Decimal::ONE).unwrap();
        }
        ledger
    }

    /// The rows say the same as cash and holdings of the account, to the last digit.
    fn agrees(fills: &[Fill]) -> Vec<RoundTrip> {
        let trips = round_trips(fills).unwrap();
        let ledger = account(fills);
        for currency in [Currency::INR, Currency::USD] {
            let mut cash = dec!(100000);
            for trip in trips.iter().filter(|t| t.currency == currency) {
                cash += match trip.result {
                    Some(result) => {
                        let gross = trip.exit_value.unwrap() - trip.entry_value;
                        assert_eq!(result, gross * trip.side.sign() - trip.charges, "{trip:?}");
                        result
                    }
                    None => -trip.entry_value * trip.side.sign() - trip.charges,
                };
            }
            assert_eq!(cash, ledger.cash_balance(currency).amount);
        }
        for (id, position) in &ledger.positions {
            let own = || trips.iter().filter(|t| t.instrument == *id);
            let in_currency = own().filter(|t| t.currency == position.currency);
            let realized: Decimal = in_currency.filter_map(|t| t.result).sum();
            assert_eq!(realized, position.realized_pnl, "{id}");
            let open = own().filter(|t| t.state == TripState::Open);
            let held: Decimal = open.map(|t| t.qty * t.side.sign()).sum();
            assert_eq!(held, position.net_qty(), "{id}");
        }
        trips
    }

    #[test]
    fn a_position_bought_and_sold_in_parts_is_one_round_trip() {
        let trips = agrees(&[
            infy(1, Side::Buy, dec!(10), dec!(1000), dec!(11.88)),
            infy(3, Side::Buy, dec!(5), dec!(1100), dec!(6.53)),
            infy(8, Side::Sell, dec!(12), dec!(1200), dec!(30.10)),
            infy(12, Side::Sell, dec!(3), dec!(900), dec!(18.12)),
        ]);
        let [trip] = &trips[..] else {
            panic!("{trips:?}")
        };
        assert_eq!(trip.state, TripState::Closed);
        assert_eq!((trip.first_ns, trip.last_ns), (DAY_NS, Some(12 * DAY_NS)));
        assert_eq!(trip.qty, dec!(15));
        // 10 at 1000 and 5 at 1100, sold as 12 at 1200 and 3 at 900.
        assert_eq!(trip.entry_value, dec!(15500));
        assert_eq!(trip.exit_value, Some(dec!(17100)));
        assert_eq!(trip.exit_price(), Some(dec!(1140)));
        assert_eq!(trip.charges, dec!(66.63));
        assert_eq!(trip.result, Some(dec!(1533.37)));
        assert_eq!(trip.order_ids.len(), 4);
    }

    #[test]
    fn what_was_sold_of_an_open_position_has_its_result_and_the_rest_has_none() {
        let trips = agrees(&[
            infy(1, Side::Buy, dec!(10), dec!(1000), dec!(10)),
            infy(2, Side::Buy, dec!(10), dec!(1200), dec!(20)),
            infy(5, Side::Sell, dec!(15), dec!(1300), dec!(6)),
        ]);
        let [sold, open] = &trips[..] else {
            panic!("{trips:?}")
        };
        assert_eq!((sold.state, sold.qty), (TripState::PartClosed, dec!(15)));
        // The first ten and five of the second ten, with half of its charges.
        assert_eq!(sold.entry_value, dec!(16000));
        assert_eq!(sold.charges, dec!(26));
        assert_eq!(sold.result, Some(dec!(3474)));
        assert_eq!((open.state, open.qty), (TripState::Open, dec!(5)));
        assert_eq!((open.first_ns, open.last_ns), (2 * DAY_NS, None));
        assert_eq!((open.entry_value, open.charges), (dec!(6000), dec!(10)));
        assert_eq!((open.result, open.result_pct()), (None, None));
    }

    #[test]
    fn a_sale_beyond_the_holding_ends_one_round_trip_and_begins_a_short_one() {
        let trips = agrees(&[
            infy(1, Side::Buy, dec!(10), dec!(100), dec!(1)),
            infy(2, Side::Sell, dec!(15), dec!(120), dec!(3)),
            infy(4, Side::Buy, dec!(5), dec!(90), dec!(1)),
        ]);
        let [long, short] = &trips[..] else {
            panic!("{trips:?}")
        };
        // Two thirds of the charges of the sale are for the ten shares.
        assert_eq!((long.side, long.result), (Side::Buy, Some(dec!(197))));
        assert_eq!((short.side, short.qty), (Side::Sell, dec!(5)));
        assert_eq!(short.entry_price(), Some(dec!(120)));
        assert_eq!(short.exit_price(), Some(dec!(90)));
        assert_eq!((short.charges, short.result), (dec!(2), Some(dec!(148))));
        assert_eq!(short.first_ns, 2 * DAY_NS);
        assert_eq!(short.order_ids, ["o2".into(), "o4".into()].into());
    }

    #[test]
    fn shares_and_currencies_stay_apart() {
        let us =
            |day, side, price| fill("AAPL", (day, side, dec!(2), price, dec!(0)), Currency::USD);
        let trips = agrees(&[
            infy(1, Side::Buy, dec!(1), dec!(1000), dec!(1)),
            us(1, Side::Buy, dec!(200)),
            us(2, Side::Sell, dec!(210)),
            infy(3, Side::Sell, dec!(1), dec!(1010), dec!(1)),
            // Bought again: another round trip.
            infy(4, Side::Buy, dec!(1), dec!(1000), dec!(1)),
            infy(5, Side::Sell, dec!(1), dec!(990), dec!(1)),
        ]);
        let results: Vec<_> = trips
            .iter()
            .map(|t| (t.currency.code(), t.result.unwrap()))
            .collect();
        assert_eq!(
            results,
            [("USD", dec!(20)), ("INR", dec!(8)), ("INR", dec!(-12))]
        );
    }

    #[test]
    fn any_order_of_trades_adds_up_to_the_account() {
        // A fixed series of numbers, so that a failure can be repeated.
        let mut seed = 20_261_227_u64;
        let mut next = |below: u64| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % below
        };
        for _ in 0..200 {
            let mut fills = Vec::new();
            for day in 1..30 {
                let side = if next(2) == 0 { Side::Buy } else { Side::Sell };
                let qty = Decimal::from(1 + next(20));
                let price = Decimal::new(5_000 + next(9_000) as i64, 2);
                let fee = Decimal::new(next(4_000) as i64, 2);
                let (symbol, currency) = [
                    ("INFY.NS", Currency::INR),
                    ("SBIN.BO", Currency::INR),
                    ("AAPL", Currency::USD),
                ][next(3) as usize];
                fills.push(fill(symbol, (day, side, qty, price, fee), currency));
            }
            agrees(&fills);
        }
    }
}
