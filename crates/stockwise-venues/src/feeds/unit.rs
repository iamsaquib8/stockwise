//! From the unit Yahoo quotes a listing in to its main currency, before anything is parsed.
//!
//! Every parser gets its answer through [`to_main`], so none can see a price in pence.

use crate::http::parse_decimal_value;
use crate::traits::VenueError;
use rust_decimal_macros::dec;
use serde_json::Value;
use stockwise_types::{InstrumentId, Price, QuoteUnit};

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

/// `low` and `high` of a bar, widened to hold its open and close when those lie at most 1% outside.
/// Yahoo has such bars for London funds, where the open is a trade its range leaves out. A larger
/// gap is left as it is, so that the bar is refused.
pub(super) fn range_with((open, close): (Price, Price), low: Price, high: Price) -> (Price, Price) {
    let (least, most) = (low.min(open).min(close), high.max(open).max(close));
    let near =
        |a: Price, b: Price| (a.as_decimal() - b.as_decimal()).abs() <= b.as_decimal() * dec!(0.01);
    if near(least, low) && near(most, high) {
        (least, most)
    } else {
        (low, high)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;

    #[test]
    fn only_a_small_gap_beside_a_bar_is_closed() {
        let px = |p: Decimal| Price::try_new(p).unwrap();
        let range = |open, low, high, close| {
            let (low, high) = range_with((px(open), px(close)), px(low), px(high));
            (low.as_decimal(), high.as_decimal())
        };
        // CSPX.L in 2026, as recorded.
        assert_eq!(
            range(dec!(726.74), dec!(728.07), dec!(739.16), dec!(735.31)),
            (dec!(726.74), dec!(739.16))
        );
        assert_eq!(
            range(dec!(5), dec!(4), dec!(6), dec!(5)),
            (dec!(4), dec!(6))
        );
        // A price in another unit, or a wrong one, stays visible.
        assert_eq!(
            range(dec!(126), dec!(1.2), dec!(1.3), dec!(1.25)),
            (dec!(1.2), dec!(1.3))
        );
        assert_eq!(
            range(dec!(90), dec!(95), dec!(99), dec!(97)),
            (dec!(95), dec!(99))
        );
    }
}
