//! Experimental IPO analysis and post-listing anchor lock-in tracker.
//!
//! Strictly factual and educational: computes OFS vs fresh-issue splits, implied valuation at
//! the lower and upper price band, sector-peer median comparisons, post-listing price changes,
//! and 30-day / 90-day anchor lock-in expiry dates. Never emits apply/avoid recommendations,
//! price targets, or unverified GMP claims.

use chrono::{Duration, NaiveDate};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use stockwise_types::{Currency, private_fs};
use thiserror::Error;

/// Factual disclaimer attached to IPO analysis outputs.
pub const FACTUAL_DISCLAIMER: &str = "Educational and factual data only. Not investment advice, not an apply/avoid recommendation, and contains no price targets or unverified grey market claims.";

/// Format version for persisted `ipos.json`.
pub const STORE_FORMAT: u32 = 1;

/// High-OFS threshold noted as an objective structural fact (70%).
pub const HIGH_OFS_THRESHOLD_PCT: f64 = 70.0;

/// Anchor lock-in expiry days (50% after 30 days, remaining 50% after 90 days).
pub const ANCHOR_LOCKIN_30D: i64 = 30;
pub const ANCHOR_LOCKIN_90D: i64 = 90;

/// Typed errors for IPO parsing, validation, and storage.
#[derive(Debug, Error)]
pub enum IpoError {
    #[error("invalid IPO record `{id}`: {reason}")]
    InvalidRecord { id: String, reason: String },
    #[error("invalid market `{0}`: expected nse_mainboard, bse_mainboard, nse_sme, bse_sme, or us")]
    InvalidMarket(String),
    #[error("invalid status `{0}`: expected upcoming, open, closed, or listed")]
    InvalidStatus(String),
    #[error("invalid TOML IPO file: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("invalid CSV IPO file at line {line}: {reason}")]
    Csv { line: usize, reason: String },
    #[error("failed to read or write `{path}`: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("IPO store `{path}` is damaged: {source}")]
    CorruptStore {
        path: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("failed to serialize IPO store `{path}`: {source}")]
    SerializeStore {
        path: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("IPO store format {found} is newer than supported format {supported}")]
    NewerFormat { found: u32, supported: u32 },
}

/// Exchange segment of an IPO.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Market {
    NseMainboard,
    BseMainboard,
    NseSme,
    BseSme,
    Us,
}

impl Market {
    /// Whether this is an Indian SME board issue.
    #[must_use]
    pub const fn is_sme(self) -> bool {
        matches!(self, Self::NseSme | Self::BseSme)
    }

    /// Whether this is an Indian mainboard issue.
    #[must_use]
    pub const fn is_indian_mainboard(self) -> bool {
        matches!(self, Self::NseMainboard | Self::BseMainboard)
    }

    /// Default currency for this market.
    #[must_use]
    pub const fn default_currency(self) -> Currency {
        match self {
            Self::Us => Currency::USD,
            _ => Currency::INR,
        }
    }

    /// Canonical lowercase label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NseMainboard => "nse_mainboard",
            Self::BseMainboard => "bse_mainboard",
            Self::NseSme => "nse_sme",
            Self::BseSme => "bse_sme",
            Self::Us => "us",
        }
    }
}

impl fmt::Display for Market {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Market {
    type Err = IpoError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "nse_mainboard" | "nse" => Ok(Self::NseMainboard),
            "bse_mainboard" | "bse" => Ok(Self::BseMainboard),
            "nse_sme" => Ok(Self::NseSme),
            "bse_sme" => Ok(Self::BseSme),
            "us" | "nasdaq" | "nyse" => Ok(Self::Us),
            other => Err(IpoError::InvalidMarket(other.to_string())),
        }
    }
}

/// Lifecycle state of an IPO as of a given date.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IpoStatus {
    Upcoming,
    Open,
    Closed,
    Listed,
}

impl IpoStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Upcoming => "upcoming",
            Self::Open => "open",
            Self::Closed => "closed",
            Self::Listed => "listed",
        }
    }
}

impl fmt::Display for IpoStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for IpoStatus {
    type Err = IpoError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "upcoming" => Ok(Self::Upcoming),
            "open" => Ok(Self::Open),
            "closed" => Ok(Self::Closed),
            "listed" => Ok(Self::Listed),
            other => Err(IpoError::InvalidStatus(other.to_string())),
        }
    }
}

fn default_true() -> bool {
    true
}

/// One IPO entry with RHP terms, demand multiples, valuation inputs, and post-listing prices.
///
/// Prices, lot investments, issue sizes, EPS, BVPS, and share counts use exact `Decimal`.
/// Subscription multiples, percentages, and valuation ratios use `f64`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpoRecord {
    /// Stable unique identifier (e.g. `acme-tech-2026`).
    pub id: String,
    /// Company display name.
    pub name: String,
    /// Listed ticker symbol if known (e.g. `ACME.NS` or `ACME`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Exchange segment.
    pub market: Market,
    /// Sector or industry label used for peer matching.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sector: Option<String>,
    /// Issue currency; defaults to the market's currency if omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<Currency>,
    /// Bidding open date.
    pub open_date: NaiveDate,
    /// Bidding close date.
    pub close_date: NaiveDate,
    /// Basis of allotment date, if known. Under SEBI rules, anchor lock-in counts from allotment date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allotment_date: Option<NaiveDate>,
    /// Listing date, if scheduled or completed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listing_date: Option<NaiveDate>,
    /// Lower end of price band (exact `Decimal`).
    pub price_band_low: Decimal,
    /// Upper end of price band (exact `Decimal`).
    pub price_band_high: Decimal,
    /// Final allotted issue price, if fixed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_price: Option<Decimal>,
    /// Minimum lot size in shares.
    pub lot_size: u64,
    /// Minimum HNI / NII lot count (optional; defaults to market rule when absent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_hni_lots: Option<u64>,
    /// Total issue size in currency units (exact `Decimal`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_issue_size: Option<Decimal>,
    /// Fresh issue portion in currency units (exact `Decimal`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fresh_issue_size: Option<Decimal>,
    /// Offer-for-sale (OFS) portion in currency units (exact `Decimal`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ofs_size: Option<Decimal>,
    /// QIB subscription multiple (x).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qib_subscription: Option<f64>,
    /// NII / HNI subscription multiple (x).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nii_subscription: Option<f64>,
    /// Retail subscription multiple (x).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retail_subscription: Option<f64>,
    /// Total subscription multiple (x).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_subscription: Option<f64>,
    /// Post-issue total diluted share count (exact `Decimal`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shares_post_issue: Option<Decimal>,
    /// Restated trailing diluted EPS from RHP (exact `Decimal`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eps: Option<Decimal>,
    /// Post-issue book value per share (exact `Decimal`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub book_value_per_share: Option<Decimal>,
    /// Revenue growth percentage (e.g. `24.5` for `+24.5%`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revenue_growth_pct: Option<f64>,
    /// Profit-after-tax (PAT) growth percentage (e.g. `31.2` for `+31.2%`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pat_growth_pct: Option<f64>,
    /// Listing day opening price (exact `Decimal`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listing_open_price: Option<Decimal>,
    /// Latest known market price (exact `Decimal`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_price: Option<Decimal>,
    /// Whether the issue includes an anchor investor book subject to 30d/90d lock-in.
    #[serde(default = "default_true")]
    pub anchor_allocated: bool,
    /// Optional explicit anchor share count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_shares: Option<Decimal>,
    /// Explicit listed peer symbols to compare against from StockWise's figures store.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<String>,
    /// Factual RHP notes (never recommendations).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

impl IpoRecord {
    /// Effective currency for prices and issue sizes.
    #[must_use]
    pub fn effective_currency(&self) -> Currency {
        self.currency
            .unwrap_or_else(|| self.market.default_currency())
    }

    /// Validate structural invariants of an IPO record.
    pub fn validate(&self) -> Result<(), IpoError> {
        let err = |reason: &str| IpoError::InvalidRecord {
            id: if self.id.trim().is_empty() {
                "<empty>".to_string()
            } else {
                self.id.clone()
            },
            reason: reason.to_string(),
        };
        if self.id.trim().is_empty() {
            return Err(err("id must not be empty"));
        }
        if self.name.trim().is_empty() {
            return Err(err("name must not be empty"));
        }
        if self.price_band_low <= Decimal::ZERO {
            return Err(err("price_band_low must be positive"));
        }
        if self.price_band_high < self.price_band_low {
            return Err(err("price_band_high must be >= price_band_low"));
        }
        if let Some(issue) = self.issue_price
            && issue <= Decimal::ZERO
        {
            return Err(err("issue_price must be positive"));
        }
        if self.close_date < self.open_date {
            return Err(err("close_date must be on or after open_date"));
        }
        if let Some(allotment) = self.allotment_date
            && allotment < self.close_date
        {
            return Err(err("allotment_date must be on or after close_date"));
        }
        if let Some(listing) = self.listing_date {
            if listing < self.close_date {
                return Err(err("listing_date must be on or after close_date"));
            }
            if let Some(allotment) = self.allotment_date
                && listing < allotment
            {
                return Err(err("listing_date must be on or after allotment_date"));
            }
        }
        if self.lot_size == 0 {
            return Err(err("lot_size must be at least 1"));
        }
        if self.min_hni_lots == Some(0) {
            return Err(err("min_hni_lots must be at least 1 when specified"));
        }
        if self.min_retail_investment().is_none() {
            return Err(err("minimum retail investment overflows Decimal"));
        }
        if let Some(price) = self.listing_open_price
            && price < Decimal::ZERO
        {
            return Err(err("listing_open_price must be non-negative"));
        }
        if let Some(price) = self.current_price
            && price < Decimal::ZERO
        {
            return Err(err("current_price must be non-negative"));
        }
        if let Some(shares) = self.shares_post_issue
            && shares <= Decimal::ZERO
        {
            return Err(err("shares_post_issue must be positive"));
        }
        if let Some(anchor) = self.anchor_shares
            && anchor < Decimal::ZERO
        {
            return Err(err("anchor_shares must be non-negative"));
        }
        for (label, value) in [
            ("total_issue_size", self.total_issue_size),
            ("fresh_issue_size", self.fresh_issue_size),
            ("ofs_size", self.ofs_size),
        ] {
            if let Some(v) = value
                && v < Decimal::ZERO
            {
                return Err(IpoError::InvalidRecord {
                    id: if self.id.trim().is_empty() {
                        "<empty>".to_string()
                    } else {
                        self.id.clone()
                    },
                    reason: format!("{label} must be non-negative"),
                });
            }
        }
        let fresh = self.fresh_issue_size.unwrap_or(Decimal::ZERO);
        let ofs = self.ofs_size.unwrap_or(Decimal::ZERO);
        let split_sum = fresh
            .checked_add(ofs)
            .ok_or_else(|| err("fresh_issue_size + ofs_size overflows Decimal"))?;
        if let Some(total) = self.total_issue_size
            && total > Decimal::ZERO
            && split_sum > Decimal::ZERO
        {
            // Allow tiny rounding drift (0.5%) between RHP headline total and fresh + OFS.
            let max_allowed = total
                .checked_mul(Decimal::new(1005, 3))
                .ok_or_else(|| err("total_issue_size overflows Decimal"))?;
            if split_sum > max_allowed {
                return Err(err("fresh_issue_size + ofs_size exceeds total_issue_size"));
            }
        }
        for (label, value) in [
            ("qib_subscription", self.qib_subscription),
            ("nii_subscription", self.nii_subscription),
            ("retail_subscription", self.retail_subscription),
            ("total_subscription", self.total_subscription),
        ] {
            if let Some(v) = value
                && (!v.is_finite() || v < 0.0)
            {
                return Err(IpoError::InvalidRecord {
                    id: self.id.clone(),
                    reason: format!("{label} must be finite and non-negative"),
                });
            }
        }
        for (label, value) in [
            ("revenue_growth_pct", self.revenue_growth_pct),
            ("pat_growth_pct", self.pat_growth_pct),
        ] {
            if let Some(v) = value
                && !v.is_finite()
            {
                return Err(IpoError::InvalidRecord {
                    id: self.id.clone(),
                    reason: format!("{label} must be finite"),
                });
            }
        }
        Ok(())
    }

    /// Lifecycle status as of `today`.
    #[must_use]
    pub fn status(&self, today: NaiveDate) -> IpoStatus {
        if let Some(listing) = self.listing_date
            && today >= listing
        {
            return IpoStatus::Listed;
        }
        if today < self.open_date {
            IpoStatus::Upcoming
        } else if today <= self.close_date {
            IpoStatus::Open
        } else {
            IpoStatus::Closed
        }
    }

    /// Minimum retail application lot count (2 lots for Indian SME boards post-Jul 2025, 1 otherwise).
    #[must_use]
    pub const fn min_retail_lots(&self) -> u64 {
        if self.market.is_sme() { 2 } else { 1 }
    }

    /// Minimum retail investment at the upper price band (`price_band_high * lot_size * min_retail_lots`).
    ///
    /// Returns `None` if the multiplication overflows `Decimal`.
    #[must_use]
    pub fn min_retail_investment(&self) -> Option<Decimal> {
        let one_lot = self
            .price_band_high
            .checked_mul(Decimal::from(self.lot_size))?;
        one_lot.checked_mul(Decimal::from(self.min_retail_lots()))
    }

    /// Minimum HNI / NII investment at the upper price band, if determinable.
    ///
    /// Uses checked arithmetic and only applies the SEBI INR 2,00,000 sNII threshold when
    /// `effective_currency() == Currency::INR`.
    #[must_use]
    pub fn min_hni_investment(&self) -> Option<Decimal> {
        let one_lot = self
            .price_band_high
            .checked_mul(Decimal::from(self.lot_size))?;
        if one_lot <= Decimal::ZERO {
            return None;
        }
        let lots = if let Some(explicit) = self.min_hni_lots {
            if explicit == 0 {
                return None;
            }
            explicit
        } else if self.market.is_sme() {
            // Post-Jul 2025 SEBI/NSE SME rule: retail minimum is 2 lots, so HNI/NII starts at 3 lots
            // (or the smallest lot count exceeding INR 2,00,000 when priced in INR).
            let min_above_retail = 3u64;
            if self.effective_currency() == Currency::INR {
                lots_exceeding_threshold(one_lot, Decimal::from(200_000u64))?.max(min_above_retail)
            } else {
                min_above_retail
            }
        } else if self.market.is_indian_mainboard() && self.effective_currency() == Currency::INR {
            // Standard SEBI sNII threshold: smallest lot count exceeding INR 2,00,000.
            lots_exceeding_threshold(one_lot, Decimal::from(200_000u64))?
        } else {
            return None;
        };
        one_lot.checked_mul(Decimal::from(lots))
    }

    /// Fresh issue percentage of total issue size (`0.0..=100.0`).
    ///
    /// Returns `None` when `fresh_issue_size` is omitted or no positive denominator exists.
    #[must_use]
    pub fn fresh_issue_pct(&self) -> Option<f64> {
        let fresh = self.fresh_issue_size?;
        let denom = self.effective_total_issue_size()?;
        let pct = fresh.checked_div(denom)?.to_f64()? * 100.0;
        pct.is_finite().then_some(pct.clamp(0.0, 100.0))
    }

    /// Offer-for-sale (OFS) percentage of total issue size (`0.0..=100.0`).
    ///
    /// Returns `None` when `ofs_size` is omitted or no positive denominator exists.
    #[must_use]
    pub fn ofs_pct(&self) -> Option<f64> {
        let ofs = self.ofs_size?;
        let denom = self.effective_total_issue_size()?;
        let pct = ofs.checked_div(denom)?.to_f64()? * 100.0;
        pct.is_finite().then_some(pct.clamp(0.0, 100.0))
    }

    fn effective_total_issue_size(&self) -> Option<Decimal> {
        if let Some(total) = self.total_issue_size
            && total > Decimal::ZERO
        {
            Some(total)
        } else {
            let fresh = self.fresh_issue_size.unwrap_or(Decimal::ZERO);
            let ofs = self.ofs_size.unwrap_or(Decimal::ZERO);
            let sum = fresh.checked_add(ofs)?;
            (sum > Decimal::ZERO).then_some(sum)
        }
    }

    /// Implied valuation multiples and market cap at the lower and upper price band.
    #[must_use]
    pub fn implied_valuation(&self) -> BandValuation {
        BandValuation {
            low: self.valuation_at(self.price_band_low),
            high: self.valuation_at(self.price_band_high),
            revenue_growth_pct: self.revenue_growth_pct,
            pat_growth_pct: self.pat_growth_pct,
        }
    }

    fn valuation_at(&self, price: Decimal) -> ValuationPoint {
        let market_cap = self.shares_post_issue.and_then(|s| price.checked_mul(s));
        let pe = self.eps.and_then(|eps| {
            if eps > Decimal::ZERO {
                price.checked_div(eps)?.to_f64().filter(|v| v.is_finite())
            } else {
                None
            }
        });
        let pb = self.book_value_per_share.and_then(|bvps| {
            if bvps > Decimal::ZERO {
                price.checked_div(bvps)?.to_f64().filter(|v| v.is_finite())
            } else {
                None
            }
        });
        ValuationPoint {
            price,
            market_cap,
            pe,
            pb,
        }
    }

    /// 30-day and 90-day anchor lock-in schedule relative to `today`.
    ///
    /// Under SEBI rules, anchor lock-in counts from `allotment_date`. When `allotment_date` is
    /// omitted, `listing_date` is used as a fallback and `allotment_date_estimated` is set to `true`.
    #[must_use]
    pub fn lockin_schedule(&self, today: NaiveDate) -> Option<LockInSchedule> {
        if !self.anchor_allocated {
            return None;
        }
        let (basis_date, allotment_date_estimated) = match (self.allotment_date, self.listing_date)
        {
            (Some(allotment), _) => (allotment, false),
            (None, Some(listing)) => (listing, true),
            (None, None) => return None,
        };
        let day30 = basis_date.checked_add_signed(Duration::days(ANCHOR_LOCKIN_30D))?;
        let day90 = basis_date.checked_add_signed(Duration::days(ANCHOR_LOCKIN_90D))?;
        let day30_days_remaining = (day30 - today).num_days();
        let day90_days_remaining = (day90 - today).num_days();
        let alert = if (0..=15).contains(&day30_days_remaining) {
            LockInAlert::Upcoming30d {
                days: day30_days_remaining,
            }
        } else if (0..=15).contains(&day90_days_remaining) {
            LockInAlert::Upcoming90d {
                days: day90_days_remaining,
            }
        } else if (-7..0).contains(&day30_days_remaining) {
            LockInAlert::Recent30dExpiry
        } else if (-7..0).contains(&day90_days_remaining) {
            LockInAlert::Recent90dExpiry
        } else if day90_days_remaining < -7 {
            LockInAlert::Completed
        } else {
            LockInAlert::Scheduled
        };
        Some(LockInSchedule {
            basis_date,
            allotment_date: self.allotment_date,
            listing_date: self.listing_date,
            allotment_date_estimated,
            day30_expiry: day30,
            day90_expiry: day90,
            day30_days_remaining,
            day90_days_remaining,
            alert,
        })
    }

    /// Objective structural observations (never recommendations or price targets).
    #[must_use]
    pub fn structural_facts(
        &self,
        today: NaiveDate,
        peer_comparison: Option<&PeerComparison>,
    ) -> Vec<String> {
        let mut facts = Vec::new();
        if let Some(ofs) = self.ofs_pct()
            && ofs > HIGH_OFS_THRESHOLD_PCT
        {
            facts.push(format!(
                "OFS accounts for {ofs:.1}% of total issue size (> {HIGH_OFS_THRESHOLD_PCT:.0}% threshold)."
            ));
        }
        if let Some(fresh) = self.fresh_issue_pct()
            && fresh == 0.0
            && self.ofs_pct().unwrap_or(0.0) > 0.0
        {
            facts.push(
                "Issue is 100% offer for sale (no primary capital proceeds to the company)."
                    .to_string(),
            );
        }
        if self.market.is_sme() {
            let min_lots = self.min_retail_lots();
            let ticket = self
                .min_retail_investment()
                .map(|v| format!("{} {}", self.effective_currency().code(), v.round_dp(2)))
                .unwrap_or_else(|| "unavailable".to_string());
            facts.push(format!(
                "SME board issue: minimum retail application is {min_lots} lots of {} shares ({ticket} at upper band), which carries higher ticket size and typically lower secondary-market liquidity.",
                self.lot_size,
            ));
        }
        if let Some(cmp) = peer_comparison {
            if let Some(prem) = cmp.pe_premium_pct_high {
                let rel = if prem >= 0.0 { "above" } else { "below" };
                facts.push(format!(
                    "Implied P/E at upper band is {:.1}% {rel} listed peer median ({:.1}x across {} peer(s)).",
                    prem.abs(),
                    cmp.median_pe.unwrap_or_default(),
                    cmp.peer_count
                ));
            }
            if let Some(prem) = cmp.pb_premium_pct_high {
                let rel = if prem >= 0.0 { "above" } else { "below" };
                facts.push(format!(
                    "Implied P/B at upper band is {:.1}% {rel} listed peer median ({:.1}x).",
                    prem.abs(),
                    cmp.median_pb.unwrap_or_default()
                ));
            }
        }
        if let Some(eps) = self.eps
            && eps <= Decimal::ZERO
        {
            facts.push(
                "Reported trailing diluted EPS is non-positive; implied P/E is not meaningful."
                    .to_string(),
            );
        }
        if let Some(lockin) = self.lockin_schedule(today) {
            let basis_note = if lockin.allotment_date_estimated {
                " [estimated from listing date; allotment date not provided]"
            } else {
                ""
            };
            if lockin.day30_days_remaining >= 0 {
                facts.push(format!(
                    "30-day anchor lock-in (50% of anchor shares) expires on {} ({} day(s) from {today}){basis_note}.",
                    lockin.day30_expiry, lockin.day30_days_remaining
                ));
            }
            if lockin.day90_days_remaining >= 0 {
                facts.push(format!(
                    "90-day anchor lock-in (remaining anchor shares) expires on {} ({} day(s) from {today}){basis_note}.",
                    lockin.day90_expiry, lockin.day90_days_remaining
                ));
            }
        }
        facts
    }
}

/// Smallest integer lot count whose total value strictly exceeds `threshold`.
fn lots_exceeding_threshold(one_lot: Decimal, threshold: Decimal) -> Option<u64> {
    if one_lot <= Decimal::ZERO {
        return None;
    }
    let ratio = threshold.checked_div(one_lot)?;
    let mut n = ratio.floor().to_u64()?.checked_add(1)?;
    if Decimal::from(n).checked_mul(one_lot)? <= threshold {
        n = n.checked_add(1)?;
    }
    Some(n)
}

/// Valuation metrics at a single price point.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ValuationPoint {
    pub price: Decimal,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_cap: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pe: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pb: Option<f64>,
}

/// Implied valuation across the lower and upper price band.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BandValuation {
    pub low: ValuationPoint,
    pub high: ValuationPoint,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revenue_growth_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pat_growth_pct: Option<f64>,
}

/// Anchor lock-in alert state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LockInAlert {
    /// 30-day expiry is within the next 15 days.
    Upcoming30d { days: i64 },
    /// 90-day expiry is within the next 15 days.
    Upcoming90d { days: i64 },
    /// 30-day expiry occurred within the last 7 days.
    Recent30dExpiry,
    /// 90-day expiry occurred within the last 7 days.
    Recent90dExpiry,
    /// Expiries are more than 15 days away.
    Scheduled,
    /// Both 30-day and 90-day expiries passed more than 7 days ago.
    Completed,
}

impl LockInAlert {
    /// Short human-readable badge.
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::Upcoming30d { days: 0 } => "30d lock-in expires today".to_string(),
            Self::Upcoming30d { days } => format!("30d lock-in in {days}d"),
            Self::Upcoming90d { days: 0 } => "90d lock-in expires today".to_string(),
            Self::Upcoming90d { days } => format!("90d lock-in in {days}d"),
            Self::Recent30dExpiry => "30d lock-in recently expired".to_string(),
            Self::Recent90dExpiry => "90d lock-in recently expired".to_string(),
            Self::Scheduled => "lock-in active".to_string(),
            Self::Completed => "lock-in completed".to_string(),
        }
    }

    /// Whether this alert represents an active/upcoming supply event.
    #[must_use]
    pub const fn is_actionable(self) -> bool {
        matches!(
            self,
            Self::Upcoming30d { .. }
                | Self::Upcoming90d { .. }
                | Self::Recent30dExpiry
                | Self::Recent90dExpiry
        )
    }
}

/// 30-day (50% anchor) and 90-day (remaining anchor) lock-in dates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockInSchedule {
    /// Anchor lock-in basis date (`allotment_date` when known, else `listing_date`).
    pub basis_date: NaiveDate,
    /// Explicit basis of allotment date, when provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allotment_date: Option<NaiveDate>,
    /// Listing date, when provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listing_date: Option<NaiveDate>,
    /// True when `allotment_date` was omitted and `listing_date` was used as an estimate.
    #[serde(default)]
    pub allotment_date_estimated: bool,
    pub day30_expiry: NaiveDate,
    pub day90_expiry: NaiveDate,
    pub day30_days_remaining: i64,
    pub day90_days_remaining: i64,
    pub alert: LockInAlert,
}

impl LockInSchedule {
    /// Whether `today` falls within `window_days` before either expiry date (inclusive).
    #[must_use]
    pub fn in_guardrail_window(&self, window_days: u32, today: NaiveDate) -> bool {
        let w = i64::from(window_days);
        let d30 = (self.day30_expiry - today).num_days();
        let d90 = (self.day90_expiry - today).num_days();
        (0..=w).contains(&d30) || (0..=w).contains(&d90)
    }
}

/// Listed peer fundamentals extracted from StockWise's `figures.json` store.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerFundamentals {
    pub symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub industry: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_cap: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pe: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pb: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revenue_growth_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub earnings_growth_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub roe_pct: Option<f64>,
}

impl PeerFundamentals {
    /// Construct from a StockWise `figures.json` entry map.
    ///
    /// Converts `earnings_yield` (ratio) to P/E (`1 / ey`) and `book_yield` to P/B (`1 / by`).
    #[must_use]
    pub fn from_figures_map(
        symbol: String,
        industry: Option<String>,
        figures: &BTreeMap<String, Decimal>,
    ) -> Self {
        let positive_inv = |key: &str| {
            figures.get(key).and_then(|v| {
                let f = v.to_f64()?;
                (f.is_finite() && f > 0.0).then_some(1.0 / f)
            })
        };
        let as_pct = |key: &str| {
            figures.get(key).and_then(|v| {
                let f = v.to_f64()?;
                f.is_finite().then_some(f * 100.0)
            })
        };
        Self {
            symbol,
            industry,
            market_cap: figures.get("market_cap").copied(),
            pe: positive_inv("earnings_yield"),
            pb: positive_inv("book_yield"),
            revenue_growth_pct: as_pct("revenue_growth"),
            earnings_growth_pct: as_pct("earnings_growth"),
            roe_pct: as_pct("roe"),
        }
    }
}

/// Summary comparing an IPO's upper-band valuation against listed sector peers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerComparison {
    pub peer_count: usize,
    pub peers: Vec<PeerFundamentals>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub median_pe: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub median_pb: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub median_revenue_growth_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub median_earnings_growth_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pe_premium_pct_high: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pb_premium_pct_high: Option<f64>,
}

fn median(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.total_cmp(b));
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        Some(values[mid])
    } else {
        Some((values[mid - 1] + values[mid]) / 2.0)
    }
}

/// Compare an IPO's implied valuation against listed peers.
#[must_use]
pub fn compare_with_peers(ipo: &IpoRecord, peers: Vec<PeerFundamentals>) -> PeerComparison {
    let val = ipo.implied_valuation();
    let mut pes: Vec<f64> = peers.iter().filter_map(|p| p.pe).collect();
    let mut pbs: Vec<f64> = peers.iter().filter_map(|p| p.pb).collect();
    let mut revs: Vec<f64> = peers.iter().filter_map(|p| p.revenue_growth_pct).collect();
    let mut earns: Vec<f64> = peers.iter().filter_map(|p| p.earnings_growth_pct).collect();
    let median_pe = median(&mut pes);
    let median_pb = median(&mut pbs);
    let median_revenue_growth_pct = median(&mut revs);
    let median_earnings_growth_pct = median(&mut earns);
    let pe_premium_pct_high = match (val.high.pe, median_pe) {
        (Some(ipo_pe), Some(m)) if m > 0.0 => Some(((ipo_pe / m) - 1.0) * 100.0),
        _ => None,
    };
    let pb_premium_pct_high = match (val.high.pb, median_pb) {
        (Some(ipo_pb), Some(m)) if m > 0.0 => Some(((ipo_pb / m) - 1.0) * 100.0),
        _ => None,
    };
    PeerComparison {
        peer_count: peers.len(),
        peers,
        median_pe,
        median_pb,
        median_revenue_growth_pct,
        median_earnings_growth_pct,
        pe_premium_pct_high,
        pb_premium_pct_high,
    }
}

/// Full factual analysis report for `stockwise ipo analyze`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpoAnalysis {
    pub id: String,
    pub name: String,
    pub market: Market,
    pub currency: Currency,
    pub status: IpoStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_retail_investment: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_hni_investment: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fresh_issue_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ofs_pct: Option<f64>,
    pub valuation: BandValuation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_comparison: Option<PeerComparison>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lockin: Option<LockInSchedule>,
    pub facts: Vec<String>,
    pub disclaimer: String,
}

/// Build an objective factual analysis for one IPO record.
#[must_use]
pub fn analyze(ipo: &IpoRecord, peers: Vec<PeerFundamentals>, today: NaiveDate) -> IpoAnalysis {
    let peer_comparison = (!peers.is_empty()).then(|| compare_with_peers(ipo, peers));
    let facts = ipo.structural_facts(today, peer_comparison.as_ref());
    let lockin = ipo.lockin_schedule(today);
    IpoAnalysis {
        id: ipo.id.clone(),
        name: ipo.name.clone(),
        market: ipo.market,
        currency: ipo.effective_currency(),
        status: ipo.status(today),
        min_retail_investment: ipo.min_retail_investment(),
        min_hni_investment: ipo.min_hni_investment(),
        fresh_issue_pct: ipo.fresh_issue_pct(),
        ofs_pct: ipo.ofs_pct(),
        valuation: ipo.implied_valuation(),
        peer_comparison,
        lockin,
        facts,
        disclaimer: FACTUAL_DISCLAIMER.to_string(),
    }
}

/// Post-listing performance and lock-in radar row for `dashboard` / `tui`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PostListingEntry {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    pub market: Market,
    pub currency: Currency,
    pub listing_date: NaiveDate,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_price: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listing_open_price: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_price: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listing_gain_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_vs_issue_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lockin: Option<LockInSchedule>,
    pub in_guardrail_window: bool,
}

/// Build post-listing radar entries sorted by most recent listing date first.
#[must_use]
pub fn post_listing_radar(
    records: &[IpoRecord],
    today: NaiveDate,
    avoid_lockin_days: Option<u32>,
) -> Vec<PostListingEntry> {
    let mut entries: Vec<PostListingEntry> = records
        .iter()
        .filter_map(|rec| {
            let listing_date = rec.listing_date?;
            if listing_date > today {
                return None;
            }
            let issue_price = rec.issue_price;
            let pct_change = |price: Decimal| {
                let base = issue_price?;
                if base > Decimal::ZERO {
                    price
                        .checked_div(base)?
                        .checked_sub(Decimal::ONE)?
                        .to_f64()
                        .filter(|x| x.is_finite())
                        .map(|x| x * 100.0)
                } else {
                    None
                }
            };
            let lockin = rec.lockin_schedule(today);
            let in_guardrail_window = match (avoid_lockin_days, &lockin) {
                (Some(days), Some(sched)) => sched.in_guardrail_window(days, today),
                _ => false,
            };
            Some(PostListingEntry {
                id: rec.id.clone(),
                name: rec.name.clone(),
                symbol: rec.symbol.clone(),
                market: rec.market,
                currency: rec.effective_currency(),
                listing_date,
                issue_price,
                listing_open_price: rec.listing_open_price,
                current_price: rec.current_price,
                listing_gain_pct: rec.listing_open_price.and_then(pct_change),
                current_vs_issue_pct: rec.current_price.and_then(pct_change),
                lockin,
                in_guardrail_window,
            })
        })
        .collect();
    entries.sort_by(|a, b| {
        b.listing_date
            .cmp(&a.listing_date)
            .then_with(|| a.id.cmp(&b.id))
    });
    entries
}

/// Persistent JSON store of imported IPO records.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpoStore {
    format: u32,
    records: BTreeMap<String, IpoRecord>,
}

impl Default for IpoStore {
    fn default() -> Self {
        Self {
            format: STORE_FORMAT,
            records: BTreeMap::new(),
        }
    }
}

impl IpoStore {
    /// Load store from `path`, returning an empty store if the file does not exist.
    pub fn open(path: &Path) -> Result<Self, IpoError> {
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => {
                return Err(IpoError::Io {
                    path: path.display().to_string(),
                    source,
                });
            }
        };
        let store: Self =
            serde_json::from_slice(&bytes).map_err(|source| IpoError::CorruptStore {
                path: path.display().to_string(),
                source,
            })?;
        if store.format > STORE_FORMAT {
            return Err(IpoError::NewerFormat {
                found: store.format,
                supported: STORE_FORMAT,
            });
        }
        for (key, rec) in &store.records {
            if key != &rec.id {
                return Err(IpoError::InvalidRecord {
                    id: key.clone(),
                    reason: format!("record key `{key}` does not match record id `{}`", rec.id),
                });
            }
            rec.validate()?;
        }
        Ok(store)
    }

    /// Persist store to `path` atomically using private file permissions.
    pub fn save(&self, path: &Path) -> Result<(), IpoError> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if parent != Path::new(".") {
            private_fs::create_dir_all(parent).map_err(|source| IpoError::Io {
                path: parent.display().to_string(),
                source,
            })?;
        }
        let body = serde_json::to_vec_pretty(self).map_err(|source| IpoError::SerializeStore {
            path: path.display().to_string(),
            source,
        })?;

        let (tmp_path, mut file) = create_unique_temp(path)?;
        let write_result = (|| -> std::io::Result<()> {
            file.write_all(&body)?;
            file.sync_all()?;
            Ok(())
        })();
        drop(file);
        if let Err(source) = write_result {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(IpoError::Io {
                path: tmp_path.display().to_string(),
                source,
            });
        }
        if let Err(source) = std::fs::rename(&tmp_path, path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(IpoError::Io {
                path: path.display().to_string(),
                source,
            });
        }
        #[cfg(unix)]
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    /// Validate and insert or update records by `id`. Returns `(added, updated)`.
    pub fn upsert_many(&mut self, records: Vec<IpoRecord>) -> Result<(usize, usize), IpoError> {
        for rec in &records {
            rec.validate()?;
        }
        let (mut added, mut updated) = (0usize, 0usize);
        for rec in records {
            if self.records.insert(rec.id.clone(), rec).is_some() {
                updated += 1;
            } else {
                added += 1;
            }
        }
        Ok((added, updated))
    }

    /// Look up one record by id.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&IpoRecord> {
        self.records.get(id)
    }

    /// All stored records sorted by open date descending, then id.
    #[must_use]
    pub fn list(&self) -> Vec<&IpoRecord> {
        let mut out: Vec<&IpoRecord> = self.records.values().collect();
        out.sort_by(|a, b| b.open_date.cmp(&a.open_date).then_with(|| a.id.cmp(&b.id)));
        out
    }

    /// Whether the store has no records.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}

#[derive(Debug, Deserialize)]
struct TomlIpoFile {
    #[serde(default)]
    ipos: Vec<IpoRecord>,
}

/// Parse IPO records from a TOML file containing `[[ipos]]` entries.
pub fn parse_toml(text: &str) -> Result<Vec<IpoRecord>, IpoError> {
    let file: TomlIpoFile = toml::from_str(text)?;
    for rec in &file.ipos {
        rec.validate()?;
    }
    Ok(file.ipos)
}

fn create_unique_temp(target: &Path) -> Result<(PathBuf, std::fs::File), IpoError> {
    static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("ipos.json");
    let pid = std::process::id();
    for _ in 0..16 {
        let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".{name}.{pid}.{seq}.tmp"));
        match private_fs::create_new(&tmp) {
            Ok(file) => return Ok((tmp, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(IpoError::Io {
                    path: tmp.display().to_string(),
                    source,
                });
            }
        }
    }
    Err(IpoError::Io {
        path: target.display().to_string(),
        source: std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "failed to allocate unique temporary file",
        ),
    })
}

/// Parse IPO records from a CSV string with a header row.
///
/// Strips an optional leading UTF-8 BOM, supports RFC-4180 quoted fields (including multiline
/// quoted values and escaped `""`), and rejects unclosed quotes with the starting line number.
pub fn parse_csv(text: &str) -> Result<Vec<IpoRecord>, IpoError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut rows = parse_csv_rows(text)?.into_iter();
    let Some((_, header_cells)) = rows.next() else {
        return Err(IpoError::Csv {
            line: 1,
            reason: "empty CSV file".to_string(),
        });
    };
    let headers: Vec<String> = header_cells
        .into_iter()
        .map(|h| h.trim().to_ascii_lowercase())
        .collect();
    let col = |name: &str| headers.iter().position(|h| h == name);

    for required in [
        "id",
        "name",
        "market",
        "open_date",
        "close_date",
        "price_band_low",
        "price_band_high",
        "lot_size",
    ] {
        if col(required).is_none() {
            return Err(IpoError::Csv {
                line: 1,
                reason: format!("missing required column `{required}`"),
            });
        }
    }

    let mut out = Vec::new();
    for (line_no, cells) in rows {
        let get = |name: &str| -> Option<&str> {
            let pos = col(name)?;
            cells.get(pos).map(|s| s.trim()).filter(|s| !s.is_empty())
        };
        let req = |name: &str| -> Result<&str, IpoError> {
            get(name).ok_or_else(|| IpoError::Csv {
                line: line_no,
                reason: format!("missing required value `{name}`"),
            })
        };
        let parse_dec = |name: &str| -> Result<Option<Decimal>, IpoError> {
            match get(name) {
                None => Ok(None),
                Some(v) => Decimal::from_str(v).map(Some).map_err(|_| IpoError::Csv {
                    line: line_no,
                    reason: format!("invalid decimal in `{name}`: `{v}`"),
                }),
            }
        };
        let parse_f64 = |name: &str| -> Result<Option<f64>, IpoError> {
            match get(name) {
                None => Ok(None),
                Some(v) => f64::from_str(v).map(Some).map_err(|_| IpoError::Csv {
                    line: line_no,
                    reason: format!("invalid number in `{name}`: `{v}`"),
                }),
            }
        };
        let parse_date = |name: &str| -> Result<Option<NaiveDate>, IpoError> {
            match get(name) {
                None => Ok(None),
                Some(v) => NaiveDate::parse_from_str(v, "%Y-%m-%d")
                    .map(Some)
                    .map_err(|_| IpoError::Csv {
                        line: line_no,
                        reason: format!("invalid date in `{name}` (expected YYYY-MM-DD): `{v}`"),
                    }),
            }
        };

        let market = req("market")?
            .parse::<Market>()
            .map_err(|e| IpoError::Csv {
                line: line_no,
                reason: e.to_string(),
            })?;
        let currency = match get("currency") {
            None => None,
            Some(c) => Some(c.parse::<Currency>().map_err(|_| IpoError::Csv {
                line: line_no,
                reason: format!("invalid currency `{c}`"),
            })?),
        };
        let open_date = parse_date("open_date")?.ok_or_else(|| IpoError::Csv {
            line: line_no,
            reason: "missing `open_date`".to_string(),
        })?;
        let close_date = parse_date("close_date")?.ok_or_else(|| IpoError::Csv {
            line: line_no,
            reason: "missing `close_date`".to_string(),
        })?;
        let price_band_low = parse_dec("price_band_low")?.ok_or_else(|| IpoError::Csv {
            line: line_no,
            reason: "missing `price_band_low`".to_string(),
        })?;
        let price_band_high = parse_dec("price_band_high")?.ok_or_else(|| IpoError::Csv {
            line: line_no,
            reason: "missing `price_band_high`".to_string(),
        })?;
        let lot_size = req("lot_size")?.parse::<u64>().map_err(|_| IpoError::Csv {
            line: line_no,
            reason: "invalid `lot_size`".to_string(),
        })?;
        let min_hni_lots = match get("min_hni_lots") {
            None => None,
            Some(v) => Some(v.parse::<u64>().map_err(|_| IpoError::Csv {
                line: line_no,
                reason: format!("invalid `min_hni_lots`: `{v}`"),
            })?),
        };
        let anchor_allocated = match get("anchor_allocated") {
            None => true,
            Some(v) => match v.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => true,
                "false" | "0" | "no" => false,
                _ => {
                    return Err(IpoError::Csv {
                        line: line_no,
                        reason: format!("invalid boolean in `anchor_allocated`: `{v}`"),
                    });
                }
            },
        };
        let peers = get("peers")
            .map(|p| {
                p.split([';', '|'])
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();

        let rec = IpoRecord {
            id: req("id")?.to_string(),
            name: req("name")?.to_string(),
            symbol: get("symbol").map(String::from),
            market,
            sector: get("sector").map(String::from),
            currency,
            open_date,
            close_date,
            allotment_date: parse_date("allotment_date")?,
            listing_date: parse_date("listing_date")?,
            price_band_low,
            price_band_high,
            issue_price: parse_dec("issue_price")?,
            lot_size,
            min_hni_lots,
            total_issue_size: parse_dec("total_issue_size")?,
            fresh_issue_size: parse_dec("fresh_issue_size")?,
            ofs_size: parse_dec("ofs_size")?,
            qib_subscription: parse_f64("qib_subscription")?,
            nii_subscription: parse_f64("nii_subscription")?,
            retail_subscription: parse_f64("retail_subscription")?,
            total_subscription: parse_f64("total_subscription")?,
            shares_post_issue: parse_dec("shares_post_issue")?,
            eps: parse_dec("eps")?,
            book_value_per_share: parse_dec("book_value_per_share")?,
            revenue_growth_pct: parse_f64("revenue_growth_pct")?,
            pat_growth_pct: parse_f64("pat_growth_pct")?,
            listing_open_price: parse_dec("listing_open_price")?,
            current_price: parse_dec("current_price")?,
            anchor_allocated,
            anchor_shares: parse_dec("anchor_shares")?,
            peers,
            notes: get("notes").map(String::from),
        };
        rec.validate().map_err(|e| IpoError::Csv {
            line: line_no,
            reason: e.to_string(),
        })?;
        out.push(rec);
    }
    Ok(out)
}

/// RFC-4180 CSV parser supporting quoted multiline fields, escaped `""`, CRLF/LF, and blank-line skipping.
fn parse_csv_rows(text: &str) -> Result<Vec<(usize, Vec<String>)>, IpoError> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut line_no: usize = 1;
    let mut row_start_line: usize = 1;
    let mut chars = text.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            '"' if in_quotes => {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            }
            '"' if cur.is_empty() => {
                in_quotes = true;
            }
            ',' if !in_quotes => {
                row.push(std::mem::take(&mut cur));
            }
            '\r' | '\n' => {
                if c == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                }
                if in_quotes {
                    cur.push('\n');
                    line_no += 1;
                } else {
                    if !row.is_empty() || !cur.trim().is_empty() {
                        row.push(std::mem::take(&mut cur));
                        rows.push((row_start_line, std::mem::take(&mut row)));
                    } else {
                        cur.clear();
                    }
                    line_no += 1;
                    row_start_line = line_no;
                }
            }
            other => cur.push(other),
        }
    }

    if in_quotes {
        return Err(IpoError::Csv {
            line: row_start_line,
            reason: "unclosed quoted field".to_string(),
        });
    }
    if !row.is_empty() || !cur.trim().is_empty() {
        row.push(cur);
        rows.push((row_start_line, row));
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn sample_mainboard() -> IpoRecord {
        IpoRecord {
            id: "acme-tech-2026".into(),
            name: "Acme Tech Ltd".into(),
            symbol: Some("ACME.NS".into()),
            market: Market::NseMainboard,
            sector: Some("IT Services".into()),
            currency: Some(Currency::INR),
            open_date: NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
            close_date: NaiveDate::from_ymd_opt(2026, 12, 3).unwrap(),
            allotment_date: None,
            listing_date: Some(NaiveDate::from_ymd_opt(2026, 12, 8).unwrap()),
            price_band_low: dec!(480),
            price_band_high: dec!(500),
            issue_price: Some(dec!(500)),
            lot_size: 30,
            min_hni_lots: None,
            total_issue_size: Some(dec!(1000000000)),
            fresh_issue_size: Some(dec!(250000000)),
            ofs_size: Some(dec!(750000000)),
            qib_subscription: Some(12.5),
            nii_subscription: Some(8.2),
            retail_subscription: Some(4.1),
            total_subscription: Some(7.6),
            shares_post_issue: Some(dec!(20000000)),
            eps: Some(dec!(12.5)),
            book_value_per_share: Some(dec!(100)),
            revenue_growth_pct: Some(22.0),
            pat_growth_pct: Some(28.5),
            listing_open_price: Some(dec!(575)),
            current_price: Some(dec!(540)),
            anchor_allocated: true,
            anchor_shares: Some(dec!(600000)),
            peers: vec!["TCS.NS".into(), "INFY.NS".into()],
            notes: None,
        }
    }

    #[test]
    fn ofs_and_fresh_issue_split_and_investment_math() {
        let ipo = sample_mainboard();
        assert_eq!(ipo.min_retail_investment(), Some(dec!(15000)));
        // Mainboard sNII > 2,00,000 => ceil(200001 / 15000) = 14 lots => 210,000.
        assert_eq!(ipo.min_hni_investment(), Some(dec!(210000)));
        assert!((ipo.fresh_issue_pct().unwrap() - 25.0).abs() < 1e-9);
        assert!((ipo.ofs_pct().unwrap() - 75.0).abs() < 1e-9);

        // Non-INR currency on mainboard must not apply INR 200,000 sNII threshold.
        let mut usd_mainboard = sample_mainboard();
        usd_mainboard.currency = Some(Currency::USD);
        assert_eq!(usd_mainboard.min_hni_investment(), None);

        // Tolerance drift slightly above 100% must clamp to 100.0%.
        let mut drift = sample_mainboard();
        drift.total_issue_size = Some(dec!(1000));
        drift.fresh_issue_size = Some(dec!(1004));
        drift.ofs_size = Some(dec!(0));
        drift.validate().unwrap();
        assert_eq!(drift.fresh_issue_pct(), Some(100.0));

        // Omitted fresh_issue_size must NOT emit "100% offer for sale".
        let mut omitted_fresh = sample_mainboard();
        omitted_fresh.fresh_issue_size = None;
        omitted_fresh.ofs_size = Some(dec!(1000000000));
        assert_eq!(omitted_fresh.fresh_issue_pct(), None);
        let facts =
            omitted_fresh.structural_facts(NaiveDate::from_ymd_opt(2026, 12, 20).unwrap(), None);
        assert!(
            !facts
                .iter()
                .any(|f| f.to_ascii_lowercase().contains("100% offer for sale"))
        );
    }

    #[test]
    fn valuation_and_peer_comparison_use_exact_band_and_medians() {
        let ipo = sample_mainboard();
        let val = ipo.implied_valuation();
        assert_eq!(val.low.market_cap, Some(dec!(9600000000)));
        assert_eq!(val.high.market_cap, Some(dec!(10000000000)));
        assert!((val.low.pe.unwrap() - 38.4).abs() < 1e-6);
        assert!((val.high.pe.unwrap() - 40.0).abs() < 1e-6);
        assert!((val.high.pb.unwrap() - 5.0).abs() < 1e-6);

        let mut peer_a = BTreeMap::new();
        peer_a.insert("earnings_yield".into(), dec!(0.04)); // P/E = 25
        peer_a.insert("book_yield".into(), dec!(0.25)); // P/B = 4
        peer_a.insert("revenue_growth".into(), dec!(0.15));
        let mut peer_b = BTreeMap::new();
        peer_b.insert("earnings_yield".into(), dec!(0.025)); // P/E = 40 -> median P/E = 32.5
        peer_b.insert("book_yield".into(), dec!(0.125)); // P/B = 8 -> median P/B = 6.0
        peer_b.insert("revenue_growth".into(), dec!(0.20));

        let peers = vec![
            PeerFundamentals::from_figures_map(
                "TCS.NS".into(),
                Some("IT Services".into()),
                &peer_a,
            ),
            PeerFundamentals::from_figures_map(
                "INFY.NS".into(),
                Some("IT Services".into()),
                &peer_b,
            ),
        ];
        let report = analyze(&ipo, peers, NaiveDate::from_ymd_opt(2026, 12, 20).unwrap());
        let cmp = report.peer_comparison.unwrap();
        assert!((cmp.median_pe.unwrap() - 32.5).abs() < 1e-6);
        assert!((cmp.median_pb.unwrap() - 6.0).abs() < 1e-6);
        assert!((cmp.pe_premium_pct_high.unwrap() - ((40.0 / 32.5 - 1.0) * 100.0)).abs() < 1e-6);
        assert!(
            report
                .facts
                .iter()
                .any(|f| f.contains("75.0%") && f.contains("OFS"))
        );
        // Ensure strictly factual output — zero advice words.
        for fact in &report.facts {
            let low = fact.to_ascii_lowercase();
            assert!(!low.contains("apply") && !low.contains("avoid") && !low.contains("buy now"));
        }
    }

    #[test]
    fn lockin_dates_and_guardrail_window() {
        let ipo = sample_mainboard();
        let today = NaiveDate::from_ymd_opt(2027, 1, 1).unwrap();
        let sched = ipo.lockin_schedule(today).unwrap();
        assert!(sched.allotment_date_estimated);
        assert_eq!(
            sched.basis_date,
            NaiveDate::from_ymd_opt(2026, 12, 8).unwrap()
        );
        assert_eq!(
            sched.day30_expiry,
            NaiveDate::from_ymd_opt(2027, 1, 7).unwrap()
        );
        assert_eq!(
            sched.day90_expiry,
            NaiveDate::from_ymd_opt(2027, 3, 8).unwrap()
        );
        assert_eq!(sched.day30_days_remaining, 6);
        assert_eq!(sched.alert, LockInAlert::Upcoming30d { days: 6 });
        assert!(sched.in_guardrail_window(7, today));
        assert!(!sched.in_guardrail_window(3, today));

        // Verify in_guardrail_window recomputes against the supplied `today`, not stale fields.
        let later = NaiveDate::from_ymd_opt(2027, 1, 5).unwrap();
        assert!(sched.in_guardrail_window(3, later));
        let past = NaiveDate::from_ymd_opt(2027, 1, 10).unwrap();
        assert!(!sched.in_guardrail_window(30, past));

        // Explicit allotment_date distinct from listing_date must drive SEBI anchor lock-in.
        let mut with_allotment = sample_mainboard();
        with_allotment.allotment_date = Some(NaiveDate::from_ymd_opt(2026, 12, 5).unwrap());
        with_allotment.listing_date = Some(NaiveDate::from_ymd_opt(2026, 12, 9).unwrap());
        let sched_allot = with_allotment.lockin_schedule(today).unwrap();
        assert!(!sched_allot.allotment_date_estimated);
        assert_eq!(
            sched_allot.basis_date,
            NaiveDate::from_ymd_opt(2026, 12, 5).unwrap()
        );
        assert_eq!(
            sched_allot.day30_expiry,
            NaiveDate::from_ymd_opt(2027, 1, 4).unwrap()
        );
        assert_eq!(
            sched_allot.day90_expiry,
            NaiveDate::from_ymd_opt(2027, 3, 5).unwrap()
        );
        assert_eq!(sched_allot.day30_days_remaining, 3);
    }

    #[test]
    fn toml_and_csv_import_round_trip() {
        let toml_text = r#"
[[ipos]]
id = "beta-sme-2026"
name = "Beta Components SME"
market = "nse_sme"
sector = "Industrials"
open_date = "2026-12-10"
close_date = "2026-12-12"
allotment_date = "2026-12-15"
listing_date = "2026-12-17"
price_band_low = "115"
price_band_high = "120"
lot_size = 1200
total_issue_size = "360000000"
fresh_issue_size = "360000000"
ofs_size = "0"
"#;
        let parsed = parse_toml(toml_text).unwrap();
        assert_eq!(parsed.len(), 1);
        // Post-Jul 2025 NSE SME rule: minimum retail is 2 lots (2 * 144,000 = 288,000);
        // HNI starts at 3 lots (3 * 144,000 = 432,000).
        assert_eq!(parsed[0].min_retail_lots(), 2);
        assert_eq!(parsed[0].min_retail_investment(), Some(dec!(288000)));
        assert_eq!(parsed[0].min_hni_investment(), Some(dec!(432000)));
        assert_eq!(
            parsed[0].allotment_date,
            NaiveDate::from_ymd_opt(2026, 12, 15)
        );

        let csv_text = "\u{feff}\
id,name,market,open_date,close_date,allotment_date,listing_date,price_band_low,price_band_high,lot_size,total_issue_size,fresh_issue_size,ofs_size,peers,notes
acme-us-2026,\"Acme Cloud, Inc.\",us,2026-12-15,2026-12-16,2026-12-16,2026-12-17,18.5,20.0,1,200000000,150000000,50000000,MSFT;GOOGL,\"line one\nline two\"
";
        let parsed_csv = parse_csv(csv_text).unwrap();
        assert_eq!(parsed_csv.len(), 1);
        assert_eq!(parsed_csv[0].name, "Acme Cloud, Inc.");
        assert_eq!(parsed_csv[0].effective_currency(), Currency::USD);
        assert_eq!(parsed_csv[0].peers, vec!["MSFT", "GOOGL"]);
        assert_eq!(parsed_csv[0].notes.as_deref(), Some("line one\nline two"));
        assert!((parsed_csv[0].ofs_pct().unwrap() - 25.0).abs() < 1e-9);
    }

    #[test]
    fn rejects_invalid_records() {
        let mut ipo = sample_mainboard();
        ipo.price_band_high = dec!(400);
        assert!(ipo.validate().is_err());

        let mut bad_open = sample_mainboard();
        bad_open.listing_open_price = Some(dec!(-1));
        assert!(bad_open.validate().is_err());

        let mut bad_cur = sample_mainboard();
        bad_cur.current_price = Some(dec!(-5));
        assert!(bad_cur.validate().is_err());

        let mut bad_shares = sample_mainboard();
        bad_shares.shares_post_issue = Some(Decimal::ZERO);
        assert!(bad_shares.validate().is_err());

        let mut bad_anchor = sample_mainboard();
        bad_anchor.anchor_shares = Some(dec!(-10));
        assert!(bad_anchor.validate().is_err());

        let mut bad_hni = sample_mainboard();
        bad_hni.min_hni_lots = Some(0);
        assert!(bad_hni.validate().is_err());

        let mut bad_allot = sample_mainboard();
        bad_allot.allotment_date = Some(NaiveDate::from_ymd_opt(2026, 12, 2).unwrap());
        assert!(bad_allot.validate().is_err());

        let mut bad_allot_after_list = sample_mainboard();
        bad_allot_after_list.allotment_date = Some(NaiveDate::from_ymd_opt(2026, 12, 10).unwrap());
        assert!(bad_allot_after_list.validate().is_err());

        // Decimal overflow in validation must return Err, never panic.
        let mut overflow_ipo = sample_mainboard();
        overflow_ipo.price_band_high = Decimal::MAX;
        overflow_ipo.lot_size = 2;
        assert!(overflow_ipo.validate().is_err());
        assert_eq!(overflow_ipo.min_retail_investment(), None);

        // Tiny lot price that overflows u64 in min_hni_investment returns None, never wraps.
        let mut tiny_lot = sample_mainboard();
        tiny_lot.price_band_low = Decimal::new(1, 20);
        tiny_lot.price_band_high = Decimal::new(1, 20);
        tiny_lot.lot_size = 1;
        assert_eq!(tiny_lot.min_hni_investment(), None);

        let bad_csv = "id,name,market,open_date,close_date,price_band_low,price_band_high,lot_size\na,b,mars,2026-12-01,2026-12-02,10,12,1\n";
        let err = parse_csv(bad_csv).unwrap_err();
        assert!(err.to_string().contains("line 2"));

        // Validation failure in CSV must preserve line context.
        let bad_band_csv = "id,name,market,open_date,close_date,price_band_low,price_band_high,lot_size\na,b,nse_mainboard,2026-12-01,2026-12-02,50,40,1\n";
        let err = parse_csv(bad_band_csv).unwrap_err();
        assert!(matches!(err, IpoError::Csv { line: 2, .. }), "got: {err:?}");

        // Unclosed quote must return a clear CSV error.
        let unclosed_csv = "id,name,market,open_date,close_date,price_band_low,price_band_high,lot_size\na,\"unclosed,nse_mainboard,2026-12-01,2026-12-02,10,12,1\n";
        let err = parse_csv(unclosed_csv).unwrap_err();
        assert!(
            err.to_string().contains("unclosed quoted field"),
            "got: {err}"
        );
    }

    #[test]
    fn post_listing_radar_computes_gains_and_sorts_newest_first() {
        let mut older = sample_mainboard();
        older.id = "older".into();
        older.listing_date = Some(NaiveDate::from_ymd_opt(2026, 11, 1).unwrap());
        let mut no_issue = sample_mainboard();
        no_issue.id = "no-issue".into();
        no_issue.issue_price = None;
        no_issue.listing_date = Some(NaiveDate::from_ymd_opt(2026, 12, 10).unwrap());
        let newer = sample_mainboard();
        let today = NaiveDate::from_ymd_opt(2027, 1, 1).unwrap();
        let radar = post_listing_radar(&[older, no_issue, newer], today, Some(7));
        assert_eq!(radar.len(), 3);
        assert_eq!(radar[0].id, "no-issue");
        assert_eq!(radar[0].issue_price, None);
        assert_eq!(radar[0].listing_gain_pct, None);
        assert_eq!(radar[0].current_vs_issue_pct, None);
        assert_eq!(radar[1].id, "acme-tech-2026");
        assert!((radar[1].listing_gain_pct.unwrap() - 15.0).abs() < 1e-6);
        assert!((radar[1].current_vs_issue_pct.unwrap() - 8.0).abs() < 1e-6);
        assert!(radar[1].in_guardrail_window);
    }

    #[test]
    fn store_persists_validates_and_upserts_atomically() {
        let dir = std::env::temp_dir().join(format!("stockwise-ipo-store-{}", std::process::id()));
        let path = dir.join("ipos.json");
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = IpoStore::open(&path).unwrap();
        assert!(store.is_empty());
        assert_eq!(store.upsert_many(vec![sample_mainboard()]).unwrap(), (1, 0));
        assert_eq!(store.upsert_many(vec![sample_mainboard()]).unwrap(), (0, 1));
        store.save(&path).unwrap();
        // No leftover temp files after atomic save.
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["ipos.json"]);
        let reopened = IpoStore::open(&path).unwrap();
        assert!(reopened.get("acme-tech-2026").is_some());

        // IpoStore::open must reject invalid stored records.
        let mut bad = sample_mainboard();
        bad.lot_size = 0;
        let bad_json = serde_json::json!({
            "format": STORE_FORMAT,
            "records": { "acme-tech-2026": bad }
        });
        std::fs::write(&path, serde_json::to_vec(&bad_json).unwrap()).unwrap();
        assert!(matches!(
            IpoStore::open(&path),
            Err(IpoError::InvalidRecord { .. })
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
