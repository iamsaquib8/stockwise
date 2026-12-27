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

/// What to say when a sell goes beyond the holding and so sells short; `None` otherwise. `waiting`
/// is what other sells of the same symbol, still waiting, may take first. A sell that fits the
/// holding never opens a short, whatever they take.
pub(super) fn short_note(
    when: When,
    side: Side,
    qty: Decimal,
    held: Decimal,
    waiting: Decimal,
    id: &InstrumentId,
) -> Option<String> {
    if side != Side::Sell || qty <= held {
        return None;
    }
    let waiting = match when {
        When::Filled => Decimal::ZERO,
        When::DryRun | When::Waiting => waiting,
    };
    let short_after = qty.checked_sub(held)?.checked_add(waiting)?;
    let verb = match (when, held.is_sign_negative() && !held.is_zero()) {
        (When::DryRun, false) => "this sell would open a short position",
        (When::DryRun, true) => "this sell would add to your short position",
        (When::Filled, false) => "this opened a short position",
        (When::Filled, true) => "this added to your short position",
        (When::Waiting, false) => "if this order fills it opens a short position",
        (When::Waiting, true) => "if this order fills it adds to your short position",
    };
    let held = held.max(Decimal::ZERO);
    let others = if waiting.is_zero() {
        String::new()
    } else {
        format!(" and sells of {} already wait", waiting.normalize())
    };
    Some(format!(
        "note: {verb} in {id}: you hold {held}{others}, so you would owe {} afterwards (paper). \
         Buy them back to close it",
        short_after.normalize()
    ))
}

/// `at market`, `limit 200`, `stop 180` or `stop 180 limit 179`.
pub(super) fn price_terms(order_type: OrderType) -> String {
    match order_type {
        OrderType::Market => "at market".into(),
        OrderType::Limit { price } => format!("limit {price}"),
        OrderType::Stop { trigger } => format!("stop {trigger}"),
        OrderType::StopLimit { trigger, limit } => format!("stop {trigger} limit {limit}"),
    }
}

/// One line per order still waiting for a price.
pub(super) fn open_order_lines(orders: &[OpenOrder]) -> Vec<String> {
    orders
        .iter()
        .map(|o| {
            // How long it lasts says nothing about an order that already has its price.
            let state = match o.by_volume.and_then(|by| by.priced) {
                Some((price, _)) => {
                    format!("has the price {price}, is booked once enough was traded for it")
                }
                None => format!("waiting, {:?}", o.tif),
            };
            format!(
                "{} {:?} {} {} {} ({state})",
                o.client_order_id,
                o.side,
                o.qty.as_decimal(),
                o.instrument,
                price_terms(o.order_type),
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
        let note = |side, qty, held| short_note(When::DryRun, side, qty, held, dec!(0), &id);
        assert_eq!(note(Side::Sell, dec!(2), dec!(2)), None);
        assert_eq!(note(Side::Buy, dec!(2), dec!(0)), None);
        let opened = note(Side::Sell, dec!(3), dec!(2)).unwrap();
        assert!(
            opened.contains("open a short") && opened.contains("owe 1 "),
            "{opened}"
        );
        // Another sell may take the holding first.
        let note_beside = |when, qty| short_note(when, Side::Sell, qty, dec!(2), dec!(2), &id);
        let more = note_beside(When::Waiting, dec!(3)).unwrap();
        assert!(
            more.contains("sells of 2 already wait") && more.contains("owe 3 "),
            "{more}"
        );
        assert_eq!(note_beside(When::Waiting, dec!(2)), None);
        assert!(
            note_beside(When::Filled, dec!(3))
                .unwrap()
                .contains("owe 1 ")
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
            by_volume: None,
        };
        assert_eq!(
            open_order_lines(&[order]),
            ["c1 Buy 5 NSE:INFY limit 1500 (waiting, Day)"]
        );
    }
}
