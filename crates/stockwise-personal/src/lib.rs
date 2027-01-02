//! Experimental opt-in personal portfolio helpers for StockWise.
//!
//! Everything in this crate is strictly **educational lot math and awareness** — not tax filing,
//! legal, or financial advice. Always verify holding periods, exemptions, rates, and charges
//! with a qualified tax professional.

pub mod tax_lots;

pub use tax_lots::{
    ClosedLot, DISCLAIMER, FinancialYear, FyCloseAlert, FySummary, HarvestCandidate, LtcgCandidate,
    OpenLot, RoundTripCharges, TaxError, TaxReport, TaxRules, TaxSplit, TaxTerm, TaxTrade,
    UnrealizedLot, compute_report, estimate_round_trip, fy_close_alert,
};
