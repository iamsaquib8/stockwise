//! Typed domain errors for `stockwise-types`.

use crate::instrument::InstrumentId;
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

    /// A price feed quotes in a unit that is not in the table of known ones.
    #[error("the price feed quotes in `{0}`, which is not a currency StockWise knows")]
    UnknownQuoteUnit(String),

    /// A `Price` was zero or negative.
    #[error("price must be strictly positive, got {0}")]
    NonPositivePrice(Decimal),

    /// A quote or order book had `bid > ask`.
    #[error("crossed book: bid {bid} exceeds ask {ask}")]
    CrossedBook { bid: Decimal, ask: Decimal },

    /// An `InstrumentSpec` or `Position` contract multiplier was zero or negative.
    #[error("contract multiplier must be strictly positive, got {0}")]
    InvalidMultiplier(Decimal),

    /// An `InstrumentSpec` lot size was zero or negative.
    #[error("lot size must be strictly positive, got {0}")]
    InvalidLotSize(Decimal),

    /// A derivative contract, quote, or option chain violated a structural invariant.
    #[error("invalid derivative contract: {0}")]
    InvalidDerivativeContract(String),

    /// Attempted operation across mismatched instruments.
    #[error("instrument mismatch: expected {expected}, got {actual}")]
    InstrumentMismatch {
        expected: InstrumentId,
        actual: InstrumentId,
    },

    /// Attempted arithmetic on `Money` values denominated in different currencies.
    #[error("currency mismatch: expected {expected}, got {actual}")]
    CurrencyMismatch {
        expected: Currency,
        actual: Currency,
    },

    /// A `Fill` quantity was zero or negative.
    #[error("fill quantity must be strictly positive, got {0}")]
    InvalidFillQty(Decimal),

    /// An order quantity was zero or negative.
    #[error("order quantity must be strictly positive, got {0}")]
    InvalidOrderQty(Decimal),

    /// A market event quantity/size was negative.
    #[error("quantity must be non-negative, got {0}")]
    NegativeQuantity(Decimal),

    /// A `Bar` had `close_ts_ns < open_ts_ns`.
    #[error("invalid bar timestamps: close_ts_ns {close_ts_ns} precedes open_ts_ns {open_ts_ns}")]
    InvalidBarTimestamps { open_ts_ns: i64, close_ts_ns: i64 },

    /// A `Bar` violated OHLC ordering (`low <= open, close <= high`).
    #[error("invalid bar OHLC bounds: open={open}, high={high}, low={low}, close={close}")]
    InvalidBarOhlc {
        open: Decimal,
        high: Decimal,
        low: Decimal,
        close: Decimal,
    },

    /// A `Bar` had negative volume.
    #[error("bar volume must be non-negative, got {0}")]
    NegativeVolume(Decimal),

    /// An order or execution identifier was empty.
    #[error("order id must not be empty")]
    EmptyOrderId,

    /// An `OrderIntent::Amend` specified neither `new_qty` nor `new_limit`.
    #[error("order amendment must specify at least one of new_qty or new_limit")]
    EmptyOrderAmend,

    /// A `RiskLimits` threshold was non-positive.
    #[error("invalid risk limit {field}: must be strictly positive, got {value}")]
    InvalidRiskLimit { field: &'static str, value: Decimal },

    /// `Money::apportion_minor` received empty, all-zero, or overflowing weights.
    #[error("allocation weights must be non-empty with a positive sum")]
    InvalidAllocationWeights,

    /// Exact `Decimal` arithmetic overflowed 96-bit precision.
    #[error("decimal arithmetic overflow")]
    ArithmeticOverflow,
}
