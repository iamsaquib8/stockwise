//! Massive (formerly Polygon) stock splits adapter (`GET /stocks/v1/splits`).
//!
//! Uses existing `venue:massive` keyring credentials and shares the persisted [`Pace`] rate
//! limiter (5 requests/minute).

use super::{ActionQuery, ActionSource, parse_date_opt, parse_decimal_opt, redact_secret};
use crate::feeds::massive::{self, DEFAULT_BASE_URL, MassiveCredentials, Pace};
use crate::http::{DEFAULT_TIMEOUT_SECS, build_http_client, map_reqwest_error, read_checked_body};
use crate::secrets::{Secret, SecretBackend};
use crate::traits::VenueError;
use async_trait::async_trait;
use reqwest::Client;
use rust_decimal::Decimal;
use serde_json::Value;
use std::path::Path;
use std::time::Duration;
use stockwise_types::{ActionKind, ActionTerms, InstrumentId, SourceRef, UpcomingAction};

pub const ID: &str = "massive";
pub const CACHE_TTL: Duration = Duration::from_secs(6 * 3600);

/// Massive splits source backed by `https://api.massive.com/stocks/v1/splits`.
#[derive(Debug)]
pub struct MassiveActionsSource {
    base_url: String,
    api_key: Result<Secret, String>,
    client: Option<Client>,
    pace: Pace,
}

impl MassiveActionsSource {
    /// Open using `venue:massive` from `backend`, persisting rate-limit state in `pace_dir`.
    #[must_use]
    pub fn from_keyring(backend: &dyn SecretBackend, pace_dir: &Path) -> Self {
        let key = crate::brokers::load_credentials::<MassiveCredentials>(ID, backend)
            .map_err(|_| "not configured in keyring (venue:massive)".to_string())
            .and_then(|c| {
                if c.api_key.is_real() {
                    Ok(Secret::new(c.api_key.expose().trim()))
                } else {
                    Err("not configured in keyring (venue:massive)".to_string())
                }
            });
        Self::build(DEFAULT_BASE_URL, key, pace_dir, Duration::from_secs(61))
    }

    /// Build against a custom base URL and pace window (for offline mock-server tests).
    pub fn with_base_url(
        base_url: &str,
        creds: MassiveCredentials,
        pace_dir: &Path,
        pace_window: Duration,
    ) -> Result<Self, VenueError> {
        if !creds.api_key.is_real() {
            return Err(VenueError::AuthMissing(ID.into()));
        }
        Ok(Self::build(
            base_url,
            Ok(Secret::new(creds.api_key.expose().trim())),
            pace_dir,
            pace_window,
        ))
    }

    fn build(
        base_url: &str,
        api_key: Result<Secret, String>,
        pace_dir: &Path,
        pace_window: Duration,
    ) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
            client: build_http_client(DEFAULT_TIMEOUT_SECS).ok(),
            pace: Pace::new(pace_dir.join("requests.json"), pace_window),
        }
    }
}

fn parse_splits_response(
    body: &str,
    fallback_instrument: &InstrumentId,
    fetched_at_ns: i64,
) -> Result<Vec<UpcomingAction>, VenueError> {
    let root: Value = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("{ID}: invalid JSON: {e}")))?;
    if !matches!(root["status"].as_str(), Some("OK" | "DELAYED")) {
        return Err(VenueError::Parse(format!("{ID}: status is not OK")));
    }
    let Some(rows) = root.get("results").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let ex_date = parse_date_opt(row.get("execution_date").and_then(Value::as_str));
        let Some(ex_date) = ex_date else {
            continue;
        };
        let instrument = row
            .get("ticker")
            .and_then(Value::as_str)
            .and_then(|t| t.replace('.', "-").parse::<InstrumentId>().ok())
            .map_or_else(|| fallback_instrument.canonical(), |id| id.canonical());
        let split_to = parse_decimal_opt(row.get("split_to"));
        let split_from = parse_decimal_opt(row.get("split_from"));
        let kind = match row.get("adjustment_type").and_then(Value::as_str) {
            Some("reverse_split") => ActionKind::ReverseSplit,
            Some("stock_dividend") => ActionKind::StockDividend,
            Some("forward_split") => ActionKind::Split,
            _ => match (split_to, split_from) {
                (Some(to), Some(from)) if to < from => ActionKind::ReverseSplit,
                _ => ActionKind::Split,
            },
        };
        let terms = match (split_to, split_from) {
            (Some(new), Some(old)) if new > Decimal::ZERO && old > Decimal::ZERO => {
                Some(ActionTerms::Ratio { new, old })
            }
            _ => None,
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
impl ActionSource for MassiveActionsSource {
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
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| VenueError::Http(format!("{ID}: HTTP client unavailable")))?;
        let from_s = query.from.format("%Y-%m-%d").to_string();
        let to_s = query.to.format("%Y-%m-%d").to_string();
        let mut all = Vec::new();
        for id in &query.symbols {
            let Some(ticker) = massive::ticker(id) else {
                continue;
            };
            self.pace
                .turn()
                .await
                .map_err(|e| VenueError::Http(format!("{ID}: pace state failed: {e}")))?;
            let resp = client
                .get(format!("{}/stocks/v1/splits", self.base_url))
                .bearer_auth(key.expose())
                .query(&[
                    ("ticker", ticker.as_str()),
                    ("execution_date.gte", from_s.as_str()),
                    ("execution_date.lte", to_s.as_str()),
                    ("sort", "execution_date.asc"),
                    ("limit", "100"),
                ])
                .send()
                .await
                .map_err(|e| map_reqwest_error(ID, e))?;
            let body = read_checked_body(ID, resp)
                .await
                .map_err(|err| VenueError::Http(redact_secret(&err.to_string(), key.expose())))?;
            all.extend(parse_splits_response(&body, id, query.now_ns)?);
        }
        Ok(all)
    }
}
