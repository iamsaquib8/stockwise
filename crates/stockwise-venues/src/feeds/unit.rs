//! From the unit Yahoo quotes a listing in to its main currency, before anything is parsed.
//!
//! Every parser gets its answer through [`to_main`], so none can see a price in pence.

use crate::http::parse_decimal_value;
use crate::traits::VenueError;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::Value;
use stockwise_types::{InstrumentId, QuoteUnit};

/// Prices beside the bars.
const META_PRICES: &[&str] = &[
    "regularMarketPrice",
    "fulldayPrice",
    "previousClose",
    "chartPreviousClose",
    "regularMarketDayHigh",
    "regularMarketDayLow",
    "fiftyTwoWeekHigh",
    "fiftyTwoWeekLow",
    "bid",
    "ask",
];

/// The unit `meta` names, when it is one of a currency. Indices are in points and contracts have
/// units of their own.
fn unit_of(meta: &Value) -> Option<Result<QuoteUnit, VenueError>> {
    let kind = meta["instrumentType"].as_str().unwrap_or_default();
    let symbol = meta["symbol"].as_str().unwrap_or_default();
    if matches!(kind, "INDEX" | "FUTURE" | "CURRENCY" | "CRYPTOCURRENCY")
        || symbol.starts_with('^')
        || symbol.contains('=')
    {
        return None;
    }
    let code = meta["currency"].as_str()?;
    Some(QuoteUnit::from_feed(code).map_err(|e| VenueError::Unsupported(e.to_string())))
}

fn scale(value: &mut Value, unit: QuoteUnit) -> Result<(), VenueError> {
    if value.is_null() {
        return Ok(());
    }
    let main = unit
        .to_main(parse_decimal_value(value, "price")?)
        .ok_or_else(|| VenueError::Parse("yahoo price out of range".into()))?;
    // Text, because a JSON number would go through a float.
    *value = Value::String(main.normalize().to_string());
    Ok(())
}

/// `result` of a chart answer with every price and dividend in the main currency.
pub(super) fn to_main(mut result: Value) -> Result<Value, VenueError> {
    let Some(Ok(unit)) = result.get("meta").and_then(unit_of) else {
        return Ok(result);
    };
    if unit.small_name().is_none() {
        return Ok(result);
    }
    for key in META_PRICES {
        if let Some(price) = result.pointer_mut(&format!("/meta/{key}")) {
            scale(price, unit)?;
        }
    }
    for path in ["/indicators/quote", "/indicators/adjclose"] {
        let rows = result.pointer_mut(path).and_then(Value::as_array_mut);
        for (name, column) in rows
            .into_iter()
            .flatten()
            .filter_map(Value::as_object_mut)
            .flatten()
        {
            let prices = column.as_array_mut().filter(|_| name != "volume");
            for price in prices.into_iter().flatten() {
                scale(price, unit)?;
            }
        }
    }
    let paid = result
        .pointer_mut("/events/dividends")
        .and_then(Value::as_object_mut);
    for event in paid.into_iter().flat_map(|all| all.values_mut()) {
        if let Some(amount) = event.get_mut("amount") {
            scale(amount, unit)?;
        }
    }
    Ok(result)
}

/// `instrument` with the unit that `result` names. An error when the prices cannot be read without
/// one: the currency is missing, or it may be a small unit that is not known.
pub(super) fn with_unit(
    result: &Value,
    instrument: &InstrumentId,
) -> Result<InstrumentId, VenueError> {
    match result.get("meta").and_then(unit_of) {
        Some(Ok(unit)) => Ok(instrument.clone().with_unit(unit)),
        Some(Err(e)) if instrument.currency_from_feed() || instrument.quote_currency().is_ok() => {
            Err(e)
        }
        None if instrument.currency_from_feed() => Err(VenueError::Unsupported(format!(
            "the price feed does not say which currency {instrument} is quoted in"
        ))),
        _ => Ok(instrument.clone()),
    }
}

/// `low` and `high` of a bar as they can be used, or `None` when the bar has to be left out because
/// nobody can have traded at its open or close. `before` is the close of the bar before it.
///
/// Up to 1% outside, the range is widened to hold them: a London auction is a trade that Yahoo's
/// range leaves out. Further out it is a wrong price. So is an open outside the range that only
/// repeats the close before, which Yahoo gives for a share that did not trade at the open.
pub(super) fn range_with(
    (open, close): (Decimal, Decimal),
    (low, high): (Decimal, Decimal),
    before: Option<Decimal>,
) -> Option<(Decimal, Decimal)> {
    let (least, most) = (low.min(open).min(close), high.max(open).max(close));
    if least <= Decimal::ZERO || low > high {
        return None;
    }
    let near = |a: Decimal, b: Decimal, share: Decimal| (a - b).abs() <= b * share;
    // Yahoo rounds the close before an answer to a few decimals.
    let repeated = before.is_some_and(|before| near(open, before, dec!(0.0001)));
    if repeated && !(low..=high).contains(&open) {
        return None;
    }
    (near(least, low, dec!(0.01)) && near(most, high, dec!(0.01))).then_some((least, most))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_range_is_widened_only_for_a_price_somebody_can_have_had() {
        let range =
            |open, low, high, close, before| range_with((open, close), (low, high), Some(before));
        // CSPX.L in 2026, as recorded.
        assert_eq!(
            range(
                dec!(726.74),
                dec!(728.07),
                dec!(739.16),
                dec!(735.31),
                dec!(720)
            ),
            Some((dec!(726.74), dec!(739.16)))
        );
        // The same gap, but the open is the close of the day before.
        assert_eq!(
            range(
                dec!(726.74),
                dec!(728.07),
                dec!(739.16),
                dec!(735.31),
                dec!(726.74)
            ),
            None
        );
        // Inside the range such an open is a price like any other.
        let whole = Some((dec!(4), dec!(6)));
        assert_eq!(range(dec!(5), dec!(4), dec!(6), dec!(5), dec!(5)), whole);
        // A price in another unit, or a wrong one.
        assert_eq!(
            range(dec!(126), dec!(1.2), dec!(1.3), dec!(1.25), dec!(1.2)),
            None
        );
        assert_eq!(
            range(dec!(90), dec!(95), dec!(99), dec!(97), dec!(96)),
            None
        );
        assert_eq!(range(dec!(5), dec!(6), dec!(4), dec!(5), dec!(5)), None);
        assert_eq!(range(dec!(0), dec!(4), dec!(6), dec!(5), dec!(5)), None);
    }
}
