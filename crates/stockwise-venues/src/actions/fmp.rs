//! Financial Modeling Prep (FMP) stock splits calendar adapter (`GET /stable/splits-calendar`).
//!
//! Optional user-keyed provider (`venue:fmp` -> `{"api_key": "..."}`).
//! Clamps the query window to 90 days and redacts the API key from all errors.

use super::{
    ActionQuery, ActionSource, load_api_key, parse_date_opt, parse_decimal_opt, redact_secret,
};
use crate::http::{DEFAULT_TIMEOUT_SECS, build_http_client, map_reqwest_error, read_checked_body};
use crate::secrets::{Secret, SecretBackend};
use crate::traits::VenueError;
use async_trait::async_trait;
use chrono::Duration as ChronoDuration;
use reqwest::Client;
use rust_decimal::Decimal;
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::Duration;
use stockwise_types::{ActionKind, ActionTerms, InstrumentId, SourceRef, UpcomingAction};

pub const ID: &str = "fmp";
pub const DEFAULT_BASE_URL: &str = "https://financialmodelingprep.com";
pub const CACHE_TTL: Duration = Duration::from_secs(12 * 3600);
const MAX_WINDOW_DAYS: i64 = 90;

/// FMP splits calendar source (`https://financialmodelingprep.com/stable/splits-calendar`).
#[derive(Debug)]
pub struct FmpActionsSource {
    base_url: String,
    api_key: Result<Secret, String>,
    client: Option<Client>,
}

impl FmpActionsSource {
    #[must_use]
    pub fn from_keyring(backend: &dyn SecretBackend) -> Self {
        Self::build(DEFAULT_BASE_URL, load_api_key(ID, backend))
    }

    #[must_use]
    pub fn with_base_url(base_url: &str, api_key: Secret) -> Self {
        let key = if api_key.is_real() {
            Ok(Secret::new(api_key.expose().trim()))
        } else {
            Err("not configured in keyring (venue:fmp)".into())
        };
        Self::build(base_url, key)
    }

    fn build(base_url: &str, api_key: Result<Secret, String>) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
            client: build_http_client(DEFAULT_TIMEOUT_SECS).ok(),
        }
    }
}

fn parse_response(
    body: &str,
    wanted: &BTreeMap<String, InstrumentId>,
    fetched_at_ns: i64,
) -> Result<Vec<UpcomingAction>, VenueError> {
    let root: Value = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("{ID}: invalid JSON: {e}")))?;
    let Some(rows) = root.as_array() else {
        return Err(VenueError::Parse(format!("{ID}: expected JSON array")));
    };
    let mut out = Vec::new();
    for row in rows {
        let Some(sym) = row.get("symbol").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        let key = sym.to_ascii_uppercase();
        let Some(instrument) = wanted.get(&key) else {
            continue;
        };
        let Some(ex_date) = parse_date_opt(row.get("date").and_then(Value::as_str)) else {
            continue;
        };
        let numerator = parse_decimal_opt(row.get("numerator"));
        let denominator = parse_decimal_opt(row.get("denominator"));
        let (kind, terms) = match (numerator, denominator) {
            (Some(new), Some(old)) if new > Decimal::ZERO && old > Decimal::ZERO => (
                if new < old {
                    ActionKind::ReverseSplit
                } else {
                    ActionKind::Split
                },
                Some(ActionTerms::Ratio { new, old }),
            ),
            _ => (ActionKind::Split, None),
        };
        out.push(UpcomingAction {
            instrument: instrument.canonical(),
            kind,
            ex_date: Some(ex_date),
            record_date: None,
            payable_date: None,
            filed_date: None,
            terms,
            sources: vec![SourceRef {
                source: ID.into(),
                url: None,
                fetched_at_ns,
                note: row
                    .get("label")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from),
            }],
            single_source: true,
            disputed: false,
            fetched_at_ns,
        });
    }
    Ok(out)
}

#[async_trait]
impl ActionSource for FmpActionsSource {
    fn id(&self) -> &'static str {
        ID
    }

    fn market(&self) -> &'static str {
        "us"
    }

    fn cache_ttl(&self) -> Duration {
        CACHE_TTL
    }

    fn configured(&self) -> Result<(), String> {
        self.api_key.as_ref().map(|_| ()).map_err(Clone::clone)
    }

    async fn fetch(&self, query: &ActionQuery) -> Result<Vec<UpcomingAction>, VenueError> {
        let key = self
            .api_key
            .as_ref()
            .map_err(|e| VenueError::AuthMissing(e.clone()))?;
        let wanted: BTreeMap<String, InstrumentId> = query
            .symbols
            .iter()
            .filter(|id| id.is_us_listing())
            .map(|id| (id.yahoo_ticker().to_ascii_uppercase(), id.canonical()))
            .collect();
        if wanted.is_empty() {
            return Ok(Vec::new());
        }
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| VenueError::Http(format!("{ID}: HTTP client unavailable")))?;
        let from_s = query.from.format("%Y-%m-%d").to_string();
        let clamped_to = query
            .to
            .min(query.from + ChronoDuration::days(MAX_WINDOW_DAYS));
        let to_s = clamped_to.format("%Y-%m-%d").to_string();
        let resp = client
            .get(format!("{}/stable/splits-calendar", self.base_url))
            .query(&[
                ("from", from_s.as_str()),
                ("to", to_s.as_str()),
                ("apikey", key.expose()),
            ])
            .send()
            .await
            .map_err(|e| map_reqwest_error(ID, e))?;
        let body = read_checked_body(ID, resp)
            .await
            .map_err(|err| VenueError::Http(redact_secret(&err.to_string(), key.expose())))?;
        parse_response(&body, &wanted, query.now_ns)
    }
}
