//! Alpaca Market Data corporate actions adapter (`GET /v1/corporate-actions`).
//!
//! Uses existing `venue:alpaca` keyring credentials and strictly enforces
//! [`AlpacaCredentials::validate`] (rejects `AK*` live-money keys).

use super::{ActionQuery, ActionSource, parse_date_opt, parse_decimal_opt, redact_secret};
use crate::brokers::{AlpacaCredentials, load_credentials};
use crate::http::{DEFAULT_TIMEOUT_SECS, build_http_client, map_reqwest_error, read_checked_body};
use crate::secrets::SecretBackend;
use crate::traits::VenueError;
use async_trait::async_trait;
use reqwest::Client;
use rust_decimal::Decimal;
use serde_json::Value;
use std::time::Duration;
use stockwise_types::{ActionKind, ActionTerms, InstrumentId, SourceRef, UpcomingAction};

pub const ID: &str = "alpaca";
pub const DEFAULT_BASE_URL: &str = "https://data.alpaca.markets";
pub const CACHE_TTL: Duration = Duration::from_secs(6 * 3600);
const TYPES: &str = "forward_split,reverse_split,unit_split,stock_dividend,rights_distribution";
const MAX_PAGES: usize = 5;

/// Alpaca corporate actions source backed by [`DEFAULT_BASE_URL`] (`GET /v1/corporate-actions`).
#[derive(Debug)]
pub struct AlpacaActionsSource {
    base_url: String,
    creds: Result<AlpacaCredentials, String>,
    client: Option<Client>,
}

impl AlpacaActionsSource {
    /// Load credentials from `backend` (`venue:alpaca`).
    #[must_use]
    pub fn from_keyring(backend: &dyn SecretBackend) -> Self {
        let creds = load_credentials::<AlpacaCredentials>(ID, backend)
            .map_err(|_| "not configured in keyring (venue:alpaca)".to_string())
            .and_then(|c| c.validate().map(|()| c).map_err(|e| e.to_string()));
        Self::from_result(DEFAULT_BASE_URL, creds)
    }

    /// Build against a custom base URL (for offline mock-server tests).
    pub fn with_base_url(base_url: &str, creds: AlpacaCredentials) -> Result<Self, VenueError> {
        creds.validate()?;
        Ok(Self::from_result(base_url, Ok(creds)))
    }

    fn from_result(base_url: &str, creds: Result<AlpacaCredentials, String>) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            creds,
            client: build_http_client(DEFAULT_TIMEOUT_SECS).ok(),
        }
    }
}

fn map_ca_type(raw: &str) -> Option<ActionKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "forward_split" | "forward_splits" => Some(ActionKind::Split),
        "reverse_split" | "reverse_splits" => Some(ActionKind::ReverseSplit),
        "unit_split" | "unit_splits" => Some(ActionKind::UnitSplit),
        "stock_dividend" | "stock_dividends" => Some(ActionKind::StockDividend),
        "rights_distribution" | "rights_distributions" => Some(ActionKind::Rights),
        _ => None,
    }
}

fn parse_item(kind: ActionKind, row: &Value, fetched_at_ns: i64) -> Option<UpcomingAction> {
    let symbol = row
        .get("symbol")
        .or_else(|| row.get("initiating_symbol"))
        .and_then(Value::as_str)?
        .trim();
    if symbol.is_empty() {
        return None;
    }
    let instrument = symbol.parse::<InstrumentId>().ok()?.canonical();
    let ex_date = parse_date_opt(row.get("ex_date").and_then(Value::as_str));
    let record_date = parse_date_opt(row.get("record_date").and_then(Value::as_str));
    let payable_date = parse_date_opt(row.get("payable_date").and_then(Value::as_str));
    let filed_date = parse_date_opt(row.get("declaration_date").and_then(Value::as_str));

    let terms = match (
        parse_decimal_opt(row.get("new_rate")),
        parse_decimal_opt(row.get("old_rate")),
        parse_decimal_opt(row.get("rate")),
    ) {
        (Some(new), Some(old), _) if new > Decimal::ZERO && old > Decimal::ZERO => {
            Some(ActionTerms::Ratio { new, old })
        }
        (_, _, Some(rate)) if rate > Decimal::ZERO => Some(ActionTerms::Ratio {
            new: rate,
            old: Decimal::ONE,
        }),
        _ => None,
    };

    Some(UpcomingAction {
        instrument,
        kind,
        ex_date,
        record_date,
        payable_date,
        filed_date,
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
    })
}

/// Parse either Alpaca's grouped object format (`corporate_actions.{forward_splits,...}`) or the
/// flat array format (`corporate_actions: [{ca_type, ...}]`).
pub(crate) fn parse_response(
    body: &str,
    fetched_at_ns: i64,
) -> Result<(Vec<UpcomingAction>, Option<String>), VenueError> {
    let root: Value = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("{ID}: invalid JSON: {e}")))?;
    let mut actions = Vec::new();
    match root.get("corporate_actions") {
        Some(Value::Object(map)) => {
            for (group_key, val) in map {
                let Some(kind) = map_ca_type(group_key) else {
                    continue;
                };
                if let Some(items) = val.as_array() {
                    for row in items {
                        if let Some(action) = parse_item(kind, row, fetched_at_ns) {
                            actions.push(action);
                        }
                    }
                }
            }
        }
        Some(Value::Array(items)) => {
            for row in items {
                let Some(kind) = row
                    .get("ca_type")
                    .and_then(Value::as_str)
                    .and_then(map_ca_type)
                else {
                    continue;
                };
                if let Some(action) = parse_item(kind, row, fetched_at_ns) {
                    actions.push(action);
                }
            }
        }
        Some(Value::Null) | None => {}
        Some(_) => {
            return Err(VenueError::Parse(format!(
                "{ID}: unexpected `corporate_actions` shape"
            )));
        }
    }
    let next_page_token = root
        .get("next_page_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    Ok((actions, next_page_token))
}

#[async_trait]
impl ActionSource for AlpacaActionsSource {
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
        self.creds.as_ref().map(|_| ()).map_err(Clone::clone)
    }

    async fn fetch(&self, query: &ActionQuery) -> Result<Vec<UpcomingAction>, VenueError> {
        let creds = self
            .creds
            .as_ref()
            .map_err(|e| VenueError::AuthMissing(e.clone()))?;
        let symbols: Vec<String> = query
            .symbols
            .iter()
            .filter(|id| id.is_us_listing())
            .map(|id| id.yahoo_ticker())
            .collect();
        if symbols.is_empty() {
            return Ok(Vec::new());
        }
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| VenueError::Http(format!("{ID}: HTTP client unavailable")))?;
        let symbols_param = symbols.join(",");
        let start = query.from.format("%Y-%m-%d").to_string();
        let end = query.to.format("%Y-%m-%d").to_string();
        let mut all = Vec::new();
        let mut page_token: Option<String> = None;

        for _ in 0..MAX_PAGES {
            let mut req = client
                .get(format!("{}/v1/corporate-actions", self.base_url))
                .header("APCA-API-KEY-ID", creds.api_key.expose())
                .header("APCA-API-SECRET-KEY", creds.api_secret.expose())
                .query(&[
                    ("symbols", symbols_param.as_str()),
                    ("types", TYPES),
                    ("start", start.as_str()),
                    ("end", end.as_str()),
                    ("region", "us"),
                    ("limit", "1000"),
                ]);
            if let Some(tok) = page_token.as_deref() {
                req = req.query(&[("page_token", tok)]);
            }
            let resp = req.send().await.map_err(|e| map_reqwest_error(ID, e))?;
            let body = read_checked_body(ID, resp).await.map_err(|err| {
                let msg = redact_secret(
                    &redact_secret(&err.to_string(), creds.api_key.expose()),
                    creds.api_secret.expose(),
                );
                VenueError::Http(msg)
            })?;
            let (page, next) = parse_response(&body, query.now_ns)?;
            all.extend(page);
            match next {
                Some(tok) => page_token = Some(tok),
                None => break,
            }
        }
        Ok(all)
    }
}
