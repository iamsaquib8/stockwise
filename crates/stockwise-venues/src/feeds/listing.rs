//! What Yahoo says about a listing next to its price: the currency and today's trading hours.

use crate::feeds::yahoo::normalize_symbol;
use crate::http::{DEFAULT_TIMEOUT_SECS, build_http_client, map_reqwest_error, read_checked_body};
use crate::traits::VenueError;
use reqwest::Url;
use serde_json::Value;
use stockwise_types::InstrumentId;

/// The currency and trading hours of a listing, each `None` when the venue does not say.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listing {
    /// Currency of its prices as the venue writes it: `GBp` is pence and `GBP` pounds.
    pub currency: Option<String>,
    /// Start and end of the regular session of the current day, in nanoseconds.
    pub session_ns: Option<(i64, i64)>,
}

fn parse(body: &str) -> Result<Listing, VenueError> {
    let body: Value =
        serde_json::from_str(body).map_err(|e| VenueError::Parse(format!("yahoo chart: {e}")))?;
    let meta = body
        .pointer("/chart/result/0/meta")
        .ok_or_else(|| VenueError::Parse("yahoo chart missing meta".to_string()))?;
    let at = |key: &str| {
        meta.pointer(&format!("/currentTradingPeriod/regular/{key}"))?
            .as_i64()?
            .checked_mul(1_000_000_000)
    };
    Ok(Listing {
        currency: meta["currency"].as_str().map(str::to_string),
        session_ns: at("start").zip(at("end")),
    })
}

pub(super) async fn fetch(base_url: &str, id: &InstrumentId) -> Result<Listing, VenueError> {
    let bad_url = || VenueError::Http(format!("invalid yahoo address {base_url}"));
    let mut url = Url::parse(base_url).map_err(|_| bad_url())?;
    url.path_segments_mut()
        .map_err(|()| bad_url())?
        .pop_if_empty()
        .extend(["v8", "finance", "chart", &normalize_symbol(id)]);
    let response = build_http_client(DEFAULT_TIMEOUT_SECS)?
        .get(url)
        .query(&[("interval", "1d"), ("range", "1d")])
        .send()
        .await
        .map_err(|e| map_reqwest_error("yahoo", e))?;
    parse(&read_checked_body("yahoo", response).await?)
}
