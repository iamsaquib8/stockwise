//! Typed domain errors for `stockwise-types`.

use crate::money::Currency;
use rust_decimal::Decimal;
use thiserror::Error;

/// Domain invariant errors produced by `stockwise-types` financial primitives.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TypesError {
    /// An `InstrumentId` string failed canonical `VENUE:SYMBOL` or `SYMBOL` parsing.
    #[error("invalid instrument id: {0:?}")]
    InvalidInstrumentId(String),

    /// A `Currency` code or explicit minor-scale specification was invalid.
    #[error("invalid currency: {0:?}")]
    InvalidCurrency(String),

    /// A `Price` was zero or negative.
    #[error("price must be strictly positive, got {0}")]
    NonPositivePrice(Decimal),

    /// A quote or order book had `bid > ask`.
    #[error("crossed book: bid {bid} exceeds ask {ask}")]
    CrossedBook { bid: Decimal, ask: Decimal },

    /// An `InstrumentSpec` contract multiplier was zero or negative.
    #[error("contract multiplier must be strictly positive, got {0}")]
    InvalidMultiplier(Decimal),

    /// An `InstrumentSpec` lot size was zero or negative.
    #[error("lot size must be strictly positive, got {0}")]
    InvalidLotSize(Decimal),

    /// Attempted arithmetic on `Money` values denominated in different currencies.
    #[error("currency mismatch: expected {expected}, got {actual}")]
    CurrencyMismatch {
        expected: Currency,
        actual: Currency,
    },

    /// `Money::apportion_minor` received empty, all-zero, or overflowing weights.
    #[error("allocation weights must be non-empty with a positive sum")]
    InvalidAllocationWeights,

    /// Exact `Decimal` arithmetic overflowed 96-bit precision.
    #[error("decimal arithmetic overflow")]
    ArithmeticOverflow,
}
