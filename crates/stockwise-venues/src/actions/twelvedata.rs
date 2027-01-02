//! Twelve Data stock splits calendar adapter (`GET /splits_calendar`).
//!
//! Optional user-keyed provider (`venue:twelvedata` -> `{"api_key": "..."}`).
//! Error messages redact the API key.

use super::{
    ActionQuery, ActionSource, load_api_key, parse_date_opt, parse_ratio_str, redact_secret,
};
use crate::http::{DEFAULT_TIMEOUT_SECS, build_http_client, map_reqwest_error, read_checked_body};
use crate::secrets::{Secret, SecretBackend};
use crate::traits::VenueError;
use async_trait::async_trait;
use reqwest::Client;
use serde_json::Value;
use std::collections::BTreeSet;
use std::time::Duration;
use stockwise_types::{ActionKind, ActionTerms, InstrumentId, SourceRef, UpcomingAction};

pub const ID: &str = "twelvedata";
pub const DEFAULT_BASE_URL: &str = "https://api.twelvedata.com";
pub const CACHE_TTL: Duration = Duration::from_secs(12 * 3600);

/// Twelve Data splits calendar source (`https://api.twelvedata.com/splits_calendar`).
#[derive(Debug)]
pub struct TwelveDataActionsSource {
    base_url: String,
    api_key: Result<Secret, String>,
    client: Option<Client>,
}

impl TwelveDataActionsSource {
    #[must_use]
    pub fn from_keyring(backend: &dyn SecretBackend) -> Self {
        Self::build(DEFAULT_BASE_URL, load_api_key(ID, backend))
    }

    #[must_use]
    pub fn with_base_url(base_url: &str, api_key: Secret) -> Self {
        let key = if api_key.is_real() {
            Ok(Secret::new(api_key.expose().trim()))
        } else {
            Err("not configured in keyring (venue:twelvedata)".into())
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
    wanted: &BTreeSet<String>,
    fetched_at_ns: i64,
    secret: &str,
) -> Result<Vec<UpcomingAction>, VenueError> {
    let root: Value = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("{ID}: invalid JSON: {e}")))?;
    if root.get("status").and_then(Value::as_str) == Some("error") {
        let msg = root
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("API error");
        return Err(VenueError::Http(format!(
            "{ID}: {}",
            redact_secret(msg, secret)
        )));
    }
    let Some(rows) = root.get("data").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for row in rows {
        let Some(sym) = row.get("symbol").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        let sym_upper = sym.to_ascii_uppercase();
        if !wanted.is_empty() && !wanted.contains(&sym_upper) {
            continue;
        }
        let Some(ex_date) = parse_date_opt(row.get("effective_date").and_then(Value::as_str))
        else {
            continue;
        };
        let exchange = row
            .get("exchange")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_uppercase();
        let raw_id = if exchange == "NSE" {
            format!("{sym_upper}.NS")
        } else if exchange == "BSE" {
            format!("{sym_upper}.BO")
        } else {
            sym_upper
        };
        let Ok(instrument) = raw_id.parse::<InstrumentId>().map(|i| i.canonical()) else {
            continue;
        };
        let terms = row
            .get("ratio")
            .and_then(Value::as_str)
            .and_then(parse_ratio_str);
        let kind = match &terms {
            Some(ActionTerms::Ratio { new, old }) if new < old => ActionKind::ReverseSplit,
            _ => ActionKind::Split,
        };
        out.push(UpcomingAction {
            instrument,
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
impl ActionSource for TwelveDataActionsSource {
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
        let wanted: BTreeSet<String> = query
            .symbols
            .iter()
            .map(|id| {
                let sym = id.yahoo_ticker();
                sym.strip_suffix(".NS")
                    .or_else(|| sym.strip_suffix(".BO"))
                    .unwrap_or(&sym)
                    .to_ascii_uppercase()
            })
            .collect();
        let start = query.from.format("%Y-%m-%d").to_string();
        let end = query.to.format("%Y-%m-%d").to_string();
        let resp = client
            .get(format!("{}/splits_calendar", self.base_url))
            .query(&[
                ("start_date", start.as_str()),
                ("end_date", end.as_str()),
                ("outputsize", "100"),
                ("apikey", key.expose()),
            ])
            .send()
            .await
            .map_err(|e| map_reqwest_error(ID, e))?;
        let body = read_checked_body(ID, resp)
            .await
            .map_err(|err| VenueError::Http(redact_secret(&err.to_string(), key.expose())))?;
        parse_response(&body, &wanted, query.now_ns, key.expose())
    }
}
