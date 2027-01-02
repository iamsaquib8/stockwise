//! EODHD splits adapter (`GET /api/splits/{SYMBOL}.{EXCHANGE}`).
//!
//! Optional user-keyed provider (`venue:eodhd` -> `{"api_key": "..."}`).
//! Supports US (`.US`), NSE (`.NSE`), and BSE (`.BSE`) listings; redacts the API token on errors.

use super::{
    ActionQuery, ActionSource, load_api_key, parse_date_opt, parse_ratio_str, redact_secret,
};
use crate::http::{DEFAULT_TIMEOUT_SECS, build_http_client, map_reqwest_error, read_checked_body};
use crate::secrets::{Secret, SecretBackend};
use crate::traits::VenueError;
use async_trait::async_trait;
use reqwest::Client;
use serde_json::Value;
use std::time::Duration;
use stockwise_types::{ActionKind, ActionTerms, InstrumentId, SourceRef, UpcomingAction};

pub const ID: &str = "eodhd";
pub const DEFAULT_BASE_URL: &str = "https://eodhd.com";
pub const CACHE_TTL: Duration = Duration::from_secs(12 * 3600);

/// EODHD splits source (`https://eodhd.com/api/splits/{sym}.{EXCHANGE}`).
#[derive(Debug)]
pub struct EodhdActionsSource {
    base_url: String,
    api_key: Result<Secret, String>,
    client: Option<Client>,
}

impl EodhdActionsSource {
    #[must_use]
    pub fn from_keyring(backend: &dyn SecretBackend) -> Self {
        Self::build(DEFAULT_BASE_URL, load_api_key(ID, backend))
    }

    #[must_use]
    pub fn with_base_url(base_url: &str, api_key: Secret) -> Self {
        let key = if api_key.is_real() {
            Ok(Secret::new(api_key.expose().trim()))
        } else {
            Err("not configured in keyring (venue:eodhd)".into())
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

fn eodhd_symbol(id: &InstrumentId) -> Option<String> {
    let ticker = id.yahoo_ticker();
    if let Some(base) = ticker.strip_suffix(".NS") {
        Some(format!("{base}.NSE"))
    } else if let Some(base) = ticker.strip_suffix(".BO") {
        Some(format!("{base}.BSE"))
    } else if id.is_us_listing() {
        Some(format!("{ticker}.US"))
    } else {
        None
    }
}

fn parse_response(
    body: &str,
    instrument: &InstrumentId,
    fetched_at_ns: i64,
) -> Result<Vec<UpcomingAction>, VenueError> {
    let root: Value = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("{ID}: invalid JSON: {e}")))?;
    let Some(rows) = root.as_array() else {
        return Err(VenueError::Parse(format!("{ID}: expected JSON array")));
    };
    let mut out = Vec::new();
    for row in rows {
        let Some(ex_date) = parse_date_opt(row.get("date").and_then(Value::as_str)) else {
            continue;
        };
        let terms = row
            .get("split")
            .and_then(Value::as_str)
            .and_then(parse_ratio_str);
        let kind = match &terms {
            Some(ActionTerms::Ratio { new, old }) if new < old => ActionKind::ReverseSplit,
            _ => ActionKind::Split,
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
                note: None,
            }],
            single_source: true,
            disputed: false,
            fetched_at_ns,
        });
    }
    Ok(out)
}

#[async_trait]
impl ActionSource for EodhdActionsSource {
    fn id(&self) -> &'static str {
        ID
    }

    fn market(&self) -> &'static str {
        "global"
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
            let Some(sym) = eodhd_symbol(id) else {
                continue;
            };
            let resp = client
                .get(format!("{}/api/splits/{sym}", self.base_url))
                .query(&[
                    ("api_token", key.expose()),
                    ("from", from_s.as_str()),
                    ("to", to_s.as_str()),
                    ("fmt", "json"),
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
