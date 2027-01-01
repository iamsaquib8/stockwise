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
use std::path::Path;
use std::str::FromStr;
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
    #[serde(default)]
    pub total_issue_size: Decimal,
    /// Fresh issue portion in currency units (exact `Decimal`).
    #[serde(default)]
    pub fresh_issue_size: Decimal,
    /// Offer-for-sale (OFS) portion in currency units (exact `Decimal`).
    #[serde(default)]
    pub ofs_size: Decimal,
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
        if let Some(listing) = self.listing_date
            && listing < self.close_date
        {
            return Err(err("listing_date must be on or after close_date"));
        }
        if self.lot_size == 0 {
            return Err(err("lot_size must be at least 1"));
        }
        if self.total_issue_size < Decimal::ZERO
            || self.fresh_issue_size < Decimal::ZERO
            || self.ofs_size < Decimal::ZERO
        {
            return Err(err("issue sizes must be non-negative"));
        }
        let split_sum = self.fresh_issue_size + self.ofs_size;
        if self.total_issue_size > Decimal::ZERO && split_sum > Decimal::ZERO {
            // Allow tiny rounding drift (0.5%) between RHP headline total and fresh + OFS.
            let max_allowed = self.total_issue_size * Decimal::new(1005, 3);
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

    /// Minimum retail investment at the upper price band (`price_band_high * lot_size`).
    #[must_use]
    pub fn min_retail_investment(&self) -> Decimal {
        self.price_band_high * Decimal::from(self.lot_size)
    }

    /// Minimum HNI / NII investment at the upper price band, if determinable.
    #[must_use]
    pub fn min_hni_investment(&self) -> Option<Decimal> {
        let one_lot = self.min_retail_investment();
        if one_lot <= Decimal::ZERO {
            return None;
        }
        let lots = if let Some(explicit) = self.min_hni_lots {
            if explicit == 0 {
                return None;
            }
            explicit
        } else if self.market.is_sme() {
            2
        } else if self.market.is_indian_mainboard() {
            // Standard SEBI sNII threshold: smallest lot count exceeding INR 2,00,000.
            let threshold = Decimal::from(200_000u64);
            let mut n = (threshold / one_lot).floor().to_u64().unwrap_or(0) + 1;
            if Decimal::from(n) * one_lot <= threshold {
                n += 1;
            }
            n
        } else {
            return None;
        };
        Some(one_lot * Decimal::from(lots))
    }

    /// Fresh issue percentage of total issue size (`0.0..=100.0`).
    #[must_use]
    pub fn fresh_issue_pct(&self) -> Option<f64> {
        let denom = self.effective_total_issue_size()?;
        let pct = (self.fresh_issue_size / denom).to_f64()? * 100.0;
        Some(pct)
    }

    /// Offer-for-sale (OFS) percentage of total issue size (`0.0..=100.0`).
    #[must_use]
    pub fn ofs_pct(&self) -> Option<f64> {
        let denom = self.effective_total_issue_size()?;
        let pct = (self.ofs_size / denom).to_f64()? * 100.0;
        Some(pct)
    }

    fn effective_total_issue_size(&self) -> Option<Decimal> {
        if self.total_issue_size > Decimal::ZERO {
            Some(self.total_issue_size)
        } else {
            let sum = self.fresh_issue_size + self.ofs_size;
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
        let market_cap = self.shares_post_issue.map(|s| price * s);
        let pe = self.eps.and_then(|eps| {
            if eps > Decimal::ZERO {
                (price / eps).to_f64()
            } else {
                None
            }
        });
        let pb = self.book_value_per_share.and_then(|bvps| {
            if bvps > Decimal::ZERO {
                (price / bvps).to_f64()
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
    #[must_use]
    pub fn lockin_schedule(&self, today: NaiveDate) -> Option<LockInSchedule> {
        if !self.anchor_allocated {
            return None;
        }
        let listing = self.listing_date?;
        let day30 = listing + Duration::days(ANCHOR_LOCKIN_30D);
        let day90 = listing + Duration::days(ANCHOR_LOCKIN_90D);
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
        } else if day30_days_remaining == -1 || (-7..0).contains(&day30_days_remaining) {
            LockInAlert::Recent30dExpiry
        } else if (-7..0).contains(&day90_days_remaining) {
            LockInAlert::Recent90dExpiry
        } else if day90_days_remaining < -7 {
            LockInAlert::Completed
        } else {
            LockInAlert::Scheduled
        };
        Some(LockInSchedule {
            listing_date: listing,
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
            facts.push(format!(
                "SME board issue: minimum lot size is {} shares ({} {} at upper band), which carries higher ticket size and typically lower secondary-market liquidity.",
                self.lot_size,
                self.effective_currency().code(),
                self.min_retail_investment().round_dp(2)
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
            if lockin.day30_days_remaining >= 0 {
                facts.push(format!(
                    "30-day anchor lock-in (50% of anchor shares) expires on {} ({} day(s) from {today}).",
                    lockin.day30_expiry, lockin.day30_days_remaining
                ));
            }
            if lockin.day90_days_remaining >= 0 {
                facts.push(format!(
                    "90-day anchor lock-in (remaining anchor shares) expires on {} ({} day(s) from {today}).",
                    lockin.day90_expiry, lockin.day90_days_remaining
                ));
            }
        }
        facts
    }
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
    pub listing_date: NaiveDate,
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
        let _ = today;
        let w = window_days as i64;
        (0..=w).contains(&self.day30_days_remaining) || (0..=w).contains(&self.day90_days_remaining)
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
    pub min_retail_investment: Decimal,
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
    pub issue_price: Decimal,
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
            let issue_price = rec.issue_price.unwrap_or(rec.price_band_high);
            let pct_change = |price: Decimal| {
                if issue_price > Decimal::ZERO {
                    ((price / issue_price) - Decimal::ONE)
                        .to_f64()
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
        Ok(store)
    }

    /// Persist store to `path` using private file permissions.
    pub fn save(&self, path: &Path) -> Result<(), IpoError> {
        if let Some(parent) = path.parent() {
            private_fs::create_dir_all(parent).map_err(|source| IpoError::Io {
                path: parent.display().to_string(),
                source,
            })?;
        }
        let body = serde_json::to_vec_pretty(self).map_err(|source| IpoError::CorruptStore {
            path: path.display().to_string(),
            source,
        })?;
        private_fs::write(path, &body).map_err(|source| IpoError::Io {
            path: path.display().to_string(),
            source,
        })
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

/// Parse IPO records from a CSV string with a header row.
pub fn parse_csv(text: &str) -> Result<Vec<IpoRecord>, IpoError> {
    let mut lines = text
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty());
    let Some((_, header_line)) = lines.next() else {
        return Err(IpoError::Csv {
            line: 1,
            reason: "empty CSV file".to_string(),
        });
    };
    let headers: Vec<String> = split_csv_row(header_line)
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
    for (idx, raw) in lines {
        let line_no = idx + 1;
        let cells = split_csv_row(raw);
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
            listing_date: parse_date("listing_date")?,
            price_band_low,
            price_band_high,
            issue_price: parse_dec("issue_price")?,
            lot_size,
            min_hni_lots,
            total_issue_size: parse_dec("total_issue_size")?.unwrap_or(Decimal::ZERO),
            fresh_issue_size: parse_dec("fresh_issue_size")?.unwrap_or(Decimal::ZERO),
            ofs_size: parse_dec("ofs_size")?.unwrap_or(Decimal::ZERO),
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
        rec.validate()?;
        out.push(rec);
    }
    Ok(out)
}

/// Minimal RFC-4180 CSV row splitter supporting quoted fields and escaped `""`.
fn split_csv_row(line: &str) -> Vec<String> {
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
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
            '"' if cur.is_empty() => in_quotes = true,
            ',' if !in_quotes => {
                cells.push(std::mem::take(&mut cur));
            }
            other => cur.push(other),
        }
    }
    cells.push(cur);
    cells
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
            listing_date: Some(NaiveDate::from_ymd_opt(2026, 12, 8).unwrap()),
            price_band_low: dec!(480),
            price_band_high: dec!(500),
            issue_price: Some(dec!(500)),
            lot_size: 30,
            min_hni_lots: None,
            total_issue_size: dec!(1000000000),
            fresh_issue_size: dec!(250000000),
            ofs_size: dec!(750000000),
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
        assert_eq!(ipo.min_retail_investment(), dec!(15000));
        // Mainboard sNII > 2,00,000 => ceil(200001 / 15000) = 14 lots => 210,000.
        assert_eq!(ipo.min_hni_investment(), Some(dec!(210000)));
        assert!((ipo.fresh_issue_pct().unwrap() - 25.0).abs() < 1e-9);
        assert!((ipo.ofs_pct().unwrap() - 75.0).abs() < 1e-9);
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
        assert_eq!(parsed[0].min_retail_investment(), dec!(144000));
        assert_eq!(parsed[0].min_hni_investment(), Some(dec!(288000)));

        let csv_text = "\
id,name,market,open_date,close_date,listing_date,price_band_low,price_band_high,lot_size,total_issue_size,fresh_issue_size,ofs_size,peers
acme-us-2026,\"Acme Cloud, Inc.\",us,2026-12-15,2026-12-16,2026-12-17,18.5,20.0,1,200000000,150000000,50000000,MSFT;GOOGL
";
        let parsed_csv = parse_csv(csv_text).unwrap();
        assert_eq!(parsed_csv.len(), 1);
        assert_eq!(parsed_csv[0].name, "Acme Cloud, Inc.");
        assert_eq!(parsed_csv[0].effective_currency(), Currency::USD);
        assert_eq!(parsed_csv[0].peers, vec!["MSFT", "GOOGL"]);
        assert!((parsed_csv[0].ofs_pct().unwrap() - 25.0).abs() < 1e-9);
    }

    #[test]
    fn rejects_invalid_records() {
        let mut ipo = sample_mainboard();
        ipo.price_band_high = dec!(400);
        assert!(ipo.validate().is_err());

        let bad_csv = "id,name,market,open_date,close_date,price_band_low,price_band_high,lot_size\na,b,mars,2026-12-01,2026-12-02,10,12,1\n";
        let err = parse_csv(bad_csv).unwrap_err();
        assert!(err.to_string().contains("line 2"));
    }

    #[test]
    fn post_listing_radar_computes_gains_and_sorts_newest_first() {
        let mut older = sample_mainboard();
        older.id = "older".into();
        older.listing_date = Some(NaiveDate::from_ymd_opt(2026, 11, 1).unwrap());
        let newer = sample_mainboard();
        let today = NaiveDate::from_ymd_opt(2027, 1, 1).unwrap();
        let radar = post_listing_radar(&[older, newer], today, Some(7));
        assert_eq!(radar.len(), 2);
        assert_eq!(radar[0].id, "acme-tech-2026");
        assert!((radar[0].listing_gain_pct.unwrap() - 15.0).abs() < 1e-6);
        assert!((radar[0].current_vs_issue_pct.unwrap() - 8.0).abs() < 1e-6);
        assert!(radar[0].in_guardrail_window);
    }

    #[test]
    fn store_persists_and_upserts() {
        let dir = std::env::temp_dir().join(format!("stockwise-ipo-store-{}", std::process::id()));
        let path = dir.join("ipos.json");
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = IpoStore::open(&path).unwrap();
        assert!(store.is_empty());
        assert_eq!(store.upsert_many(vec![sample_mainboard()]).unwrap(), (1, 0));
        assert_eq!(store.upsert_many(vec![sample_mainboard()]).unwrap(), (0, 1));
        store.save(&path).unwrap();
        let reopened = IpoStore::open(&path).unwrap();
        assert!(reopened.get("acme-tech-2026").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
