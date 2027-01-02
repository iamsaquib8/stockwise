//! SEC EDGAR Form `8-K` corporate-action filing hints adapter.
//!
//! Uses the existing keyless [`Edgar`] client and scans Form `8-K` / `8-K/A` filings for Items:
//! - `3.03` — Material Modification to Rights of Security Holders
//! - `5.03` — Amendments to Articles of Incorporation or Bylaws (often reverse splits/share changes)
//! - `8.01` — Other Events (common for buyback and split announcements)

use super::{ActionQuery, ActionSource};
use crate::edgar::Edgar;
use crate::traits::VenueError;
use async_trait::async_trait;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;
use stockwise_types::{ActionKind, ActionTerms, SourceRef, UpcomingAction, private_fs};

pub const ID: &str = "sec_edgar";
pub const CACHE_TTL: Duration = Duration::from_secs(6 * 3600);
const WATCHED_ITEMS: &[&str] = &["3.03", "5.03", "8.01"];

/// SEC EDGAR Form 8-K hint source backed by the existing [`Edgar`] client.
pub struct EdgarActionsSource {
    contact: Option<String>,
    www_base: Option<String>,
    data_base: Option<String>,
    cache_dir: PathBuf,
}

impl EdgarActionsSource {
    /// Construct using the user's configured `sec_contact` (required by SEC fair-access policy).
    #[must_use]
    pub fn new(contact: Option<&str>, cache_dir: PathBuf) -> Self {
        Self {
            contact: contact
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from),
            www_base: None,
            data_base: None,
            cache_dir,
        }
    }

    /// Build against custom local base URLs (for offline mock-server tests).
    #[must_use]
    pub fn with_base_urls(contact: &str, www: &str, data: &str, cache_dir: PathBuf) -> Self {
        Self {
            contact: Some(contact.trim().to_string()),
            www_base: Some(www.trim_end_matches('/').to_string()),
            data_base: Some(data.trim_end_matches('/').to_string()),
            cache_dir,
        }
    }

    fn build_client(&self) -> Result<Edgar, VenueError> {
        let contact = self.contact.as_deref().ok_or_else(|| {
            VenueError::AuthMissing("set `sec_contact` in stockwise.toml".to_string())
        })?;
        match (self.www_base.as_deref(), self.data_base.as_deref()) {
            (Some(www), Some(data)) => Edgar::with_base_urls(contact, www, data),
            _ => Edgar::new(contact),
        }
    }

    async fn cik_map(&self, edgar: &Edgar) -> Result<BTreeMap<String, u64>, VenueError> {
        let path = self.cache_dir.join("companies.json");
        if let Ok(bytes) = std::fs::read(&path)
            && let Ok(map) = serde_json::from_slice::<BTreeMap<String, u64>>(&bytes)
            && !map.is_empty()
        {
            return Ok(map);
        }
        let companies = edgar.companies().await?;
        let map: BTreeMap<String, u64> = companies
            .into_iter()
            .map(|c| (c.symbol.to_ascii_uppercase(), c.cik))
            .collect();
        if let Ok(bytes) = serde_json::to_vec(&map) {
            let _ = private_fs::create_dir_all(&self.cache_dir);
            let _ = private_fs::write(&path, &bytes);
        }
        Ok(map)
    }
}

#[async_trait]
impl ActionSource for EdgarActionsSource {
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
        match self.contact.as_deref() {
            Some(c) => crate::edgar::check_contact(c)
                .map(|_| ())
                .map_err(|e| format!("invalid sec_contact: {e}")),
            None => Err("set `sec_contact` in stockwise.toml".to_string()),
        }
    }

    async fn fetch(&self, query: &ActionQuery) -> Result<Vec<UpcomingAction>, VenueError> {
        let us_symbols: Vec<_> = query
            .symbols
            .iter()
            .filter(|id| id.is_us_listing())
            .collect();
        if us_symbols.is_empty() {
            return Ok(Vec::new());
        }
        let edgar = self.build_client()?;
        let ciks = self.cik_map(&edgar).await?;
        let mut out = Vec::new();
        for id in us_symbols {
            let sym = id.yahoo_ticker().to_ascii_uppercase();
            let Some(&cik) = ciks.get(&sym) else {
                continue;
            };
            let filings = edgar.filings_8k(cik).await?;
            for filing in filings {
                let matched_items: Vec<&str> = filing
                    .items
                    .iter()
                    .map(String::as_str)
                    .filter(|item| WATCHED_ITEMS.contains(item))
                    .collect();
                if matched_items.is_empty() {
                    continue;
                }
                if filing.filing_date < query.from || filing.filing_date > query.to {
                    continue;
                }
                let label = format!("Form 8-K items {}", matched_items.join(", "));
                out.push(UpcomingAction {
                    instrument: id.canonical(),
                    kind: ActionKind::FilingHint,
                    ex_date: None,
                    record_date: None,
                    payable_date: None,
                    filed_date: Some(filing.filing_date),
                    terms: Some(ActionTerms::Text { value: label }),
                    sources: vec![SourceRef {
                        source: ID.into(),
                        url: Some(filing.url),
                        fetched_at_ns: query.now_ns,
                        note: Some(filing.accession_number),
                    }],
                    single_source: true,
                    disputed: false,
                    fetched_at_ns: query.now_ns,
                });
            }
        }
        Ok(out)
    }
}
