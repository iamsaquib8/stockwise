//! Wording for `order`: short positions and orders still waiting.

use rust_decimal::Decimal;
use stockwise_engine::OpenOrder;
use stockwise_types::{InstrumentId, OrderType, Side};

/// When the sell in question takes effect.
#[derive(Debug, Clone, Copy)]
pub(super) enum When {
    DryRun,
    Filled,
    Waiting,
}

/// What to say when a sell goes beyond the holding and so sells short; `None` otherwise.
pub(super) fn short_note(
    when: When,
    side: Side,
    qty: Decimal,
    held: Decimal,
    id: &InstrumentId,
) -> Option<String> {
    let short_after = qty.checked_sub(held)?;
    if side != Side::Sell || short_after <= Decimal::ZERO {
        return None;
    }
    let verb = match (when, held.is_sign_negative() && !held.is_zero()) {
        (When::DryRun, false) => "this sell would open a short position",
        (When::DryRun, true) => "this sell would add to your short position",
        (When::Filled, false) => "this opened a short position",
        (When::Filled, true) => "this added to your short position",
        (When::Waiting, false) => "if this order fills it opens a short position",
        (When::Waiting, true) => "if this order fills it adds to your short position",
    };
    let held = held.max(Decimal::ZERO);
    Some(format!(
        "note: {verb} in {id}: you hold {held}, so you would owe {} afterwards (paper). \
         Buy them back to close it",
        short_after.normalize()
    ))
}

/// One line per order still waiting for a price.
// Printed by `order status` once the paper ledger can list waiting orders.
#[cfg_attr(not(test), expect(dead_code))]
pub(super) fn open_order_lines(orders: &[OpenOrder]) -> Vec<String> {
    orders
        .iter()
        .map(|o| {
            let price = match o.order_type {
                OrderType::Market => "at market".to_string(),
                OrderType::Limit { price } => format!("limit {price}"),
                OrderType::Stop { trigger } => format!("stop {trigger}"),
                OrderType::StopLimit { trigger, limit } => {
                    format!("stop {trigger} limit {limit}")
                }
            };
            format!(
                "{} {:?} {} {} {price} (waiting, {:?})",
                o.client_order_id,
                o.side,
                o.qty.as_decimal(),
                o.instrument,
                o.tif
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use stockwise_types::{Price, Qty, TimeInForce};

    #[test]
    fn only_a_sell_beyond_the_holding_is_short() {
        let id: InstrumentId = "TSLA".parse().unwrap();
        let note = |side, qty, held| short_note(When::DryRun, side, qty, held, &id);
        assert_eq!(note(Side::Sell, dec!(2), dec!(2)), None);
        assert_eq!(note(Side::Buy, dec!(2), dec!(0)), None);
        let opened = note(Side::Sell, dec!(3), dec!(2)).unwrap();
        assert!(
            opened.contains("open a short") && opened.contains("owe 1 "),
            "{opened}"
        );
        let added = note(Side::Sell, dec!(1), dec!(-2)).unwrap();
        assert!(
            added.contains("add to") && added.contains("owe 3 "),
            "{added}"
        );
    }

    #[test]
    fn a_waiting_order_says_what_it_waits_for() {
        let order = OpenOrder {
            client_order_id: "c1".into(),
            instrument: "NSE:INFY".parse().unwrap(),
            side: Side::Buy,
            qty: Qty::new(dec!(5)),
            order_type: OrderType::Limit {
                price: Price::try_new(dec!(1500)).unwrap(),
            },
            tif: TimeInForce::Day,
            placed_ns: 0,
        };
        assert_eq!(
            open_order_lines(&[order]),
            ["c1 Buy 5 NSE:INFY limit 1500 (waiting, Day)"]
        );
    }
}
