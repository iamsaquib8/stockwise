//! Pluggable, read-only, multi-source upcoming corporate actions calendar.
//!
//! Every adapter in this module queries only documented, ToS-compliant endpoints (or local user
//! overlay files). Nothing here scrapes exchanges, downloads NSE/BSE bhavcopy archives, or
//! mutates holdings, paper positions, orders, cash, or `stockwise.toml`.

pub mod alpaca;
pub mod bharatstock;
pub mod dalalos;
pub mod edgar;
pub mod eodhd;
pub mod fmp;
pub mod manual;
pub mod massive;
pub mod twelvedata;

use crate::brokers::load_credentials;
use crate::secrets::{Secret, SecretBackend};
use crate::traits::VenueError;
use async_trait::async_trait;
use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;
use stockwise_engine::actions::{ActionCache, CachedSourceActions, merge_actions};
use stockwise_types::{ActionTerms, InstrumentId, UpcomingAction};

/// Simple single-key credential JSON stored under `venue:{provider}` in the OS keyring.
#[derive(Clone, Deserialize)]
pub struct ApiKeyCredentials {
    pub api_key: Secret,
}

impl std::fmt::Debug for ApiKeyCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiKeyCredentials")
            .field("api_key", &self.api_key)
            .finish()
    }
}

/// Query passed to each [`ActionSource`].
#[derive(Debug, Clone)]
pub struct ActionQuery {
    /// Canonical symbols requested by the user or default universe.
    pub symbols: Vec<InstrumentId>,
    /// Inclusive start date for the calendar window.
    pub from: NaiveDate,
    /// Inclusive end date for the calendar window.
    pub to: NaiveDate,
    /// Current UTC wall-clock timestamp in nanoseconds.
    pub now_ns: i64,
}

/// Execution state for one source during a fetch run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SourceState {
    Ok,
    Cached,
    NotConfigured { reason: String },
    Error { message: String },
}

/// Per-source outcome reported alongside merged corporate actions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceStatus {
    pub source: String,
    pub market: String,
    #[serde(flatten)]
    pub outcome: SourceState,
    pub count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched_at_ns: Option<i64>,
    pub cache_ttl_secs: u64,
}

/// Trait implemented by every upcoming corporate-actions provider.
#[async_trait]
pub trait ActionSource: Send + Sync {
    /// Short stable identifier (e.g. `"alpaca"`, `"massive"`, `"sec_edgar"`).
    fn id(&self) -> &'static str;

    /// Market coverage label (e.g. `"us"`, `"india"`, `"global"`, `"local"`).
    fn market(&self) -> &'static str;

    /// How long cached records from this source remain fresh.
    fn cache_ttl(&self) -> Duration;

    /// `Ok(())` when this source has the credentials/config it needs, or `Err(reason)`.
    fn configured(&self) -> Result<(), String>;

    /// Fetch upcoming corporate actions for `query`.
    async fn fetch(&self, query: &ActionQuery) -> Result<Vec<UpcomingAction>, VenueError>;
}

/// Combined result of running all registered [`ActionSource`]s.
#[derive(Debug, Clone, Default)]
pub struct FetchReport {
    pub actions: Vec<UpcomingAction>,
    pub statuses: Vec<SourceStatus>,
}

/// Load a simple `{"api_key": "..."}` secret from `backend` under `venue:{id}`.
pub(crate) fn load_api_key(id: &str, backend: &dyn SecretBackend) -> Result<Secret, String> {
    let creds: ApiKeyCredentials = load_credentials(id, backend)
        .map_err(|_| format!("not configured in keyring (venue:{id})"))?;
    if !creds.api_key.is_real() {
        return Err(format!("not configured in keyring (venue:{id})"));
    }
    Ok(Secret::new(creds.api_key.expose().trim()))
}

/// Remove any literal secret value from error text before logging or returning it.
#[must_use]
pub fn redact_secret(text: &str, secret: &str) -> String {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return text.to_string();
    }
    text.replace(trimmed, "***")
}

pub(crate) fn parse_date_opt(raw: Option<&str>) -> Option<NaiveDate> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
}

pub(crate) fn parse_decimal_opt(value: Option<&Value>) -> Option<Decimal> {
    match value? {
        Value::String(s) => Decimal::from_str(s.trim()).ok(),
        Value::Number(n) => Decimal::from_str(&n.to_string()).ok(),
        _ => None,
    }
}

/// Parse an exact `new:old` / `new/old` / `new for old` ratio string into [`ActionTerms::Ratio`].
pub(crate) fn parse_ratio_str(raw: &str) -> Option<ActionTerms> {
    stockwise_engine::actions::parse_ratio_terms(raw)
}

/// Run all `sources`, honoring per-source cache TTLs and `offline` mode, updating `cache` in place.
///
/// Errors from one source never abort the others. When `offline` is true, no network source is
/// called; only fresh or stale cached data and 0-TTL local sources (e.g. `manual`) are returned.
pub async fn fetch_all(
    sources: &[Box<dyn ActionSource>],
    query: &ActionQuery,
    cache: &mut ActionCache,
    offline: bool,
) -> FetchReport {
    let mut raw_actions = Vec::new();
    let mut statuses = Vec::with_capacity(sources.len());

    for source in sources {
        let id = source.id();
        let market = source.market().to_string();
        let ttl = source.cache_ttl();
        let ttl_secs = ttl.as_secs();
        let ttl_ns = i64::try_from(ttl.as_nanos()).unwrap_or(i64::MAX);

        // Local 0-TTL sources (manual overlay) always read directly even when offline.
        if ttl.is_zero() {
            match source.fetch(query).await {
                Ok(items) => {
                    let count = items.len();
                    raw_actions.extend(items);
                    statuses.push(SourceStatus {
                        source: id.into(),
                        market,
                        outcome: SourceState::Ok,
                        count,
                        fetched_at_ns: Some(query.now_ns),
                        cache_ttl_secs: ttl_secs,
                    });
                }
                Err(err) => statuses.push(SourceStatus {
                    source: id.into(),
                    market,
                    outcome: SourceState::Error {
                        message: err.to_string(),
                    },
                    count: 0,
                    fetched_at_ns: None,
                    cache_ttl_secs: ttl_secs,
                }),
            }
            continue;
        }

        if let Some(cached) = cache.sources.get(id) {
            let fresh = query.now_ns.saturating_sub(cached.fetched_at_ns) < ttl_ns
                && cached.fetched_at_ns <= query.now_ns;
            if fresh || offline {
                let count = cached.actions.len();
                let fetched_at_ns = Some(cached.fetched_at_ns);
                raw_actions.extend(cached.actions.iter().cloned());
                statuses.push(SourceStatus {
                    source: id.into(),
                    market,
                    outcome: SourceState::Cached,
                    count,
                    fetched_at_ns,
                    cache_ttl_secs: ttl_secs,
                });
                continue;
            }
        }

        if offline {
            statuses.push(SourceStatus {
                source: id.into(),
                market,
                outcome: SourceState::NotConfigured {
                    reason: "offline (no cache)".into(),
                },
                count: 0,
                fetched_at_ns: None,
                cache_ttl_secs: ttl_secs,
            });
            continue;
        }

        if let Err(reason) = source.configured() {
            statuses.push(SourceStatus {
                source: id.into(),
                market,
                outcome: SourceState::NotConfigured { reason },
                count: 0,
                fetched_at_ns: None,
                cache_ttl_secs: ttl_secs,
            });
            continue;
        }

        match source.fetch(query).await {
            Ok(items) => {
                let count = items.len();
                cache.sources.insert(
                    id.to_string(),
                    CachedSourceActions {
                        fetched_at_ns: query.now_ns,
                        actions: items.clone(),
                    },
                );
                raw_actions.extend(items);
                statuses.push(SourceStatus {
                    source: id.into(),
                    market,
                    outcome: SourceState::Ok,
                    count,
                    fetched_at_ns: Some(query.now_ns),
                    cache_ttl_secs: ttl_secs,
                });
            }
            Err(err) => {
                let fallback_count = cache.sources.get(id).map_or(0, |c| {
                    raw_actions.extend(c.actions.iter().cloned());
                    c.actions.len()
                });
                statuses.push(SourceStatus {
                    source: id.into(),
                    market,
                    outcome: SourceState::Error {
                        message: err.to_string(),
                    },
                    count: fallback_count,
                    fetched_at_ns: cache.sources.get(id).map(|c| c.fetched_at_ns),
                    cache_ttl_secs: ttl_secs,
                });
            }
        }
    }

    FetchReport {
        actions: merge_actions(raw_actions),
        statuses,
    }
}

/// Build the full default suite of verified corporate-actions sources.
#[must_use]
pub fn default_sources(
    backend: &dyn SecretBackend,
    sec_contact: Option<&str>,
    cache_dir: &Path,
    manual_paths: Vec<PathBuf>,
) -> Vec<Box<dyn ActionSource>> {
    vec![
        Box::new(alpaca::AlpacaActionsSource::from_keyring(backend)),
        Box::new(massive::MassiveActionsSource::from_keyring(
            backend,
            &cache_dir.join("massive"),
        )),
        Box::new(edgar::EdgarActionsSource::new(
            sec_contact,
            cache_dir.join("edgar"),
        )),
        Box::new(twelvedata::TwelveDataActionsSource::from_keyring(backend)),
        Box::new(fmp::FmpActionsSource::from_keyring(backend)),
        Box::new(eodhd::EodhdActionsSource::from_keyring(backend)),
        Box::new(dalalos::DalalOsActionsSource::from_keyring(backend)),
        Box::new(bharatstock::BharatStockActionsSource::from_keyring(backend)),
        Box::new(manual::ManualActionsSource::new(manual_paths)),
    ]
}

#[cfg(test)]
mod tests;
