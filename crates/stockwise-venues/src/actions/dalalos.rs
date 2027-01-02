//! DalalOS corporate actions adapter for Indian equities (`GET /v1/stocks/{q}/corporate-actions`).
//!
//! Optional user-keyed provider (`venue:dalalos` -> `{"api_key": "..."}`).
//! Uses Bearer auth and a **7-day cache TTL** to stay well inside the 50 requests/month free cap.

use super::{
    ActionQuery, ActionSource, load_api_key, parse_date_opt, parse_decimal_opt, parse_ratio_str,
    redact_secret,
};
use crate::http::{DEFAULT_TIMEOUT_SECS, build_http_client, map_reqwest_error, read_checked_body};
use crate::secrets::{Secret, SecretBackend};
use crate::traits::VenueError;
use async_trait::async_trait;
use reqwest::Client;
use rust_decimal::Decimal;
use serde_json::Value;
use std::time::Duration;
use stockwise_types::{ActionKind, ActionTerms, Currency, InstrumentId, SourceRef, UpcomingAction};

pub const ID: &str = "dalalos";
pub const DEFAULT_BASE_URL: &str = "https://mcp.dalalos.in";
/// 7-day cache TTL to respect the 50 requests/month free quota.
pub const CACHE_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
const TYPES: &str = "bonus,split,consolidation,rights,buyback";

/// DalalOS Indian corporate actions source (`https://mcp.dalalos.in/v1/stocks/{q}/corporate-actions`).
#[derive(Debug)]
pub struct DalalOsActionsSource {
    base_url: String,
    api_key: Result<Secret, String>,
    client: Option<Client>,
}

impl DalalOsActionsSource {
    #[must_use]
    pub fn from_keyring(backend: &dyn SecretBackend) -> Self {
        Self::build(DEFAULT_BASE_URL, load_api_key(ID, backend))
    }

    #[must_use]
    pub fn with_base_url(base_url: &str, api_key: Secret) -> Self {
        let key = if api_key.is_real() {
            Ok(Secret::new(api_key.expose().trim()))
        } else {
            Err("not configured in keyring (venue:dalalos)".into())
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

fn india_query_symbol(id: &InstrumentId) -> Option<String> {
    if !id.is_indian_market() {
        return None;
    }
    let ticker = id.yahoo_ticker();
    let bare = ticker
        .strip_suffix(".NS")
        .or_else(|| ticker.strip_suffix(".BO"))
        .unwrap_or(&ticker);
    if bare.is_empty() {
        None
    } else {
        Some(bare.to_ascii_uppercase())
    }
}

fn map_event_type(raw: &str) -> Option<ActionKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "split" => Some(ActionKind::Split),
        "consolidation" | "reverse_split" => Some(ActionKind::ReverseSplit),
        "bonus" => Some(ActionKind::Bonus),
        "rights" => Some(ActionKind::Rights),
        "buyback" => Some(ActionKind::Buyback),
        _ => None,
    }
}

fn parse_response(
    body: &str,
    instrument: &InstrumentId,
    fetched_at_ns: i64,
) -> Result<Vec<UpcomingAction>, VenueError> {
    let root: Value = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("{ID}: invalid JSON: {e}")))?;
    let Some(rows) = root
        .get("data")
        .and_then(|d| d.get("actions"))
        .and_then(Value::as_array)
    else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for row in rows {
        let Some(kind) = row
            .get("event_type")
            .and_then(Value::as_str)
            .and_then(map_event_type)
        else {
            continue;
        };
        let ex_date = parse_date_opt(row.get("ex_date").and_then(Value::as_str));
        let record_date = parse_date_opt(row.get("record_date").and_then(Value::as_str));
        let payable_date = parse_date_opt(row.get("payment_date").and_then(Value::as_str));
        let ratio = row
            .get("ratio_text")
            .and_then(Value::as_str)
            .and_then(parse_ratio_str);
        let amount = parse_decimal_opt(row.get("amount")).filter(|a| *a > Decimal::ZERO);
        let raw_purpose = row
            .get("raw_purpose")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let terms = ratio
            .or_else(|| {
                amount.map(|amt| ActionTerms::PricePerShare {
                    amount: amt,
                    currency: Some(Currency::INR),
                })
            })
            .or_else(|| raw_purpose.clone().map(|value| ActionTerms::Text { value }));
        out.push(UpcomingAction {
            instrument: instrument.canonical(),
            kind,
            ex_date,
            record_date,
            payable_date,
            filed_date: None,
            terms,
            sources: vec![SourceRef {
                source: ID.into(),
                url: None,
                fetched_at_ns,
                note: raw_purpose,
            }],
            single_source: true,
            disputed: false,
            fetched_at_ns,
        });
    }
    Ok(out)
}

#[async_trait]
impl ActionSource for DalalOsActionsSource {
    fn id(&self) -> &'static str {
        ID
    }

    fn market(&self) -> &'static str {
        "india"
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
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| VenueError::Http(format!("{ID}: HTTP client unavailable")))?;
        let from_s = query.from.format("%Y-%m-%d").to_string();
        let to_s = query.to.format("%Y-%m-%d").to_string();
        let mut all = Vec::new();
        for id in &query.symbols {
            let Some(q) = india_query_symbol(id) else {
                continue;
            };
            let resp = client
                .get(format!("{}/v1/stocks/{q}/corporate-actions", self.base_url))
                .bearer_auth(key.expose())
                .query(&[
                    ("from_date", from_s.as_str()),
                    ("to_date", to_s.as_str()),
                    ("types", TYPES),
                ])
                .send()
                .await
                .map_err(|e| map_reqwest_error(ID, e))?;
            let body = read_checked_body(ID, resp)
                .await
                .map_err(|err| VenueError::Http(redact_secret(&err.to_string(), key.expose())))?;
            all.extend(parse_response(&body, id, query.now_ns)?);
        }
        Ok(all)
    }
}
