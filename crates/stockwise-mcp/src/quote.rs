//! What an AI app must know about a price before it repeats it: its currency, how old it is and
//! whether its market is trading.

use serde_json::{Map, Value, json};
use stockwise_types::{InstrumentId, Tick};
use stockwise_venues::history::{day_of, now_ns};
use stockwise_venues::{KeylessRouter, Listing, MarketFeed, VenueError};

const SECOND_NS: i64 = 1_000_000_000;
const MINUTE_NS: i64 = 60 * SECOND_NS;
const DAY_NS: i64 = 24 * 60 * MINUTE_NS;

/// The quote of `id`, and what the venue says about its listing.
pub(crate) async fn quote(
    router: &KeylessRouter,
    id: &InstrumentId,
) -> Result<(Tick, Map<String, Value>), VenueError> {
    if id.is_crypto_pair() {
        let tick = router.fetch_quote(id).await?;
        let about = describe(id, &tick, &Listing::default(), now_ns());
        return Ok((tick, about));
    }
    let (tick, listing) = tokio::join!(router.fetch_quote(id), router.fetch_listing(id));
    let tick = tick?;
    let about = describe(id, &tick, &listing.unwrap_or_default(), now_ns());
    Ok((tick, about))
}

pub(crate) fn describe(
    id: &InstrumentId,
    tick: &Tick,
    listing: &Listing,
    now: i64,
) -> Map<String, Value> {
    let is_index = id.symbol().starts_with('^');
    let currency = listing
        .currency
        .clone()
        .or_else(|| Some(id.quote_currency().ok()?.code().to_string()))
        .filter(|_| !is_index);
    let currency_note = match currency.as_deref() {
        Some("GBp") => Some("GBp is pence: 100 GBp = 1 GBP, so divide by 100 for pounds"),
        Some("ZAc") => Some("ZAc is South African cents: 100 ZAc = 1 ZAR"),
        Some("ILA") => Some("ILA is Israeli agorot: 100 ILA = 1 ILS"),
        Some(_) => None,
        None if is_index => Some("an index is quoted in points, not in a currency"),
        None => Some("the currency is not known; do not assume one"),
    };

    let (market_open, market_note) = if id.is_crypto_pair() {
        (Some(true), None)
    } else {
        match listing.session_ns {
            None => (None, Some("the venue did not say when this market is open")),
            Some((start, end)) if now < start || now >= end => (Some(false), None),
            Some((start, _)) if tick.ts_ns < start && now - start > 30 * MINUTE_NS => (
                None,
                Some("no trade yet in today's session: it may be a holiday"),
            ),
            Some(_) => (Some(true), None),
        }
    };
    // The chart feed calls every price "Regular", also at night.
    let session = match market_open {
        _ if id.is_crypto_pair() => json!(tick.session),
        Some(true) => json!("Regular"),
        Some(false) => json!("Closed"),
        None => Value::Null,
    };
    let of_day = tick.ts_ns.rem_euclid(DAY_NS) / SECOND_NS;
    let (h, m, s) = (of_day / 3_600, of_day / 60 % 60, of_day % 60);
    let facts = json!({
        "currency": currency,
        "currency_note": currency_note,
        "price_time": format!("{}T{h:02}:{m:02}:{s:02}Z", day_of(tick.ts_ns)),
        "age_seconds": (now - tick.ts_ns).max(0) / SECOND_NS,
        "market_open": market_open,
        "market_note": market_note,
        "session": session,
    });
    facts.as_object().cloned().unwrap_or_default()
}
