//! The Indian listing behind an ISIN, from Yahoo's search.

use super::yahoo::YahooFeed;
use crate::http::DEFAULT_TIMEOUT_SECS;
use crate::traits::{VenueError, get_paced};
use serde_json::Value;
use std::time::Duration;

/// A share or exchange-traded fund on NSE or BSE.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndianListing {
    /// Yahoo's ticker, ending in `.NS` or `.BO`.
    pub ticker: String,
    /// What Yahoo calls it, short name first. The short one is often cut off.
    pub names: Vec<String>,
}

fn parse(body: &str) -> Result<Vec<IndianListing>, VenueError> {
    let root: Value =
        serde_json::from_str(body).map_err(|e| VenueError::Parse(format!("yahoo search: {e}")))?;
    let quotes = root["quotes"]
        .as_array()
        .ok_or_else(|| VenueError::Parse("yahoo search: no quotes list".into()))?;
    let listing = |quote: &Value| {
        // Funds that are not traded on an exchange have a `.BO` ticker too.
        if !matches!(quote["quoteType"].as_str(), Some("EQUITY" | "ETF")) {
            return None;
        }
        let ticker = quote["symbol"].as_str()?;
        if !(ticker.ends_with(".NS") || ticker.ends_with(".BO")) {
            return None;
        }
        let names = ["shortname", "longname"]
            .iter()
            .filter_map(|key| quote[key].as_str())
            .map(|name| name.chars().filter(|c| !c.is_control()).collect())
            .collect();
        Some(IndianListing {
            ticker: ticker.to_string(),
            names,
        })
    };
    Ok(quotes.iter().filter_map(listing).collect())
}

impl YahooFeed {
    /// Every NSE and BSE listing Yahoo's search gives for `isin`. Only the ISIN is sent.
    pub async fn indian_listings(&self, isin: &str) -> Result<Vec<IndianListing>, VenueError> {
        let request = self
            .client()
            .get(format!("{}/v1/finance/search", self.base_url()))
            .query(&[("q", isin), ("quotesCount", "8"), ("newsCount", "0")])
            .timeout(Duration::from_secs(DEFAULT_TIMEOUT_SECS));
        parse(&get_paced("yahoo", request, Duration::from_millis(300)).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_shares_and_traded_funds_in_india_count() {
        // Shaped like Yahoo's answers of 26 December 2026.
        let body = r#"{"quotes":[
            {"symbol":"ASIANPAINT.NS","quoteType":"EQUITY","shortname":"ASIAN PAINTS LIMITED","longname":"Asian Paints Limited"},
            {"symbol":"0P0000XVU2.BO","quoteType":"MUTUALFUND","shortname":"Some Fund"},
            {"symbol":"APNT.L","quoteType":"EQUITY"},
            {"symbol":"ASIANPAINT.BO","quoteType":"ETF"}]}"#;
        let found = parse(body).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].ticker, "ASIANPAINT.NS");
        assert_eq!(
            found[0].names,
            ["ASIAN PAINTS LIMITED", "Asian Paints Limited"]
        );
        assert_eq!(found[1].ticker, "ASIANPAINT.BO");
        assert!(parse(r#"{"quotes":[]}"#).unwrap().is_empty());
        assert!(parse(r#"{"error":"no"}"#).is_err());
    }
}
