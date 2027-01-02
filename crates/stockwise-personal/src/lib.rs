//! Opt-in experimental personal-portfolio utilities for StockWise.
//!
//! Everything here is gated behind `--features personal` in the root `stockwise` binary and is
//! strictly **educational lot math, factual tracking, and awareness** — not tax filing, legal, or
//! financial advice (no tips, price targets, apply/avoid recommendations, or unverified grey market
//! claims). Always verify holding periods, exemptions, rates, and charges with a qualified tax
//! professional.

pub mod ipo;
pub mod tax_lots;

pub use tax_lots::{
    ClosedLot, DISCLAIMER, FinancialYear, FyCloseAlert, FySummary, HarvestCandidate, LtcgCandidate,
    OpenLot, RoundTripCharges, TaxError, TaxReport, TaxRules, TaxSplit, TaxTerm, TaxTrade,
    UnrealizedLot, compute_report, estimate_round_trip, fy_close_alert,
};
