//! Typed error boundary for `stockwise-engine`.

use rust_decimal::Decimal;
use stockwise_bus::BusError;
use stockwise_types::{Currency, InstrumentId, Position, Side, TypesError};
use thiserror::Error;

/// Typed rejection reasons emitted by [`crate::risk_gate::RiskGate`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, Error)]
pub enum RiskRejectReason {
    /// Emergency kill switch is armed; new orders are blocked.
    #[error("kill switch is armed")]
    KillSwitchArmed,

    /// Order failed structural validation.
    #[error("invalid order: {0}")]
    InvalidOrder(String),

    /// Target instrument is absent from the configured allowlist.
    #[error("symbol {0} is not in allowlist")]
    SymbolNotAllowed(InstrumentId),

    /// Market order lacked a mandatory reference price for risk sizing.
    #[error("missing reference price for {0}")]
    MissingReferencePrice(InstrumentId),

    /// Single-order gross notional exceeded `max_order_notional`.
    #[error("order notional {notional} exceeds limit {limit}")]
    OrderNotionalExceeded {
        /// Evaluated order gross notional.
        notional: Decimal,
        /// Configured limit.
        limit: Decimal,
    },

    /// Projected position weight exceeded `max_position_weight_pct`.
    #[error("projected position weight {projected_weight_pct}% exceeds limit {limit_pct}%")]
    PositionWeightExceeded {
        /// Projected gross position weight percentage.
        projected_weight_pct: Decimal,
        /// Configured weight limit percentage.
        limit_pct: Decimal,
    },

    /// Today's loss, realized and unrealized together, reached `max_daily_loss`.
    #[error(
        "today's loss of {} has reached the daily loss limit of {limit}{}",
        (-*.daily_pnl).normalize(), start_unknown(.unsure)
    )]
    DailyLossExceeded {
        /// Today's profit (`> 0`) or loss (`< 0`).
        daily_pnl: Decimal,
        /// Configured positive max daily loss limit.
        limit: Decimal,
        /// Holdings whose value at the start of the day is not known.
        unsure: Vec<InstrumentId>,
    },

    /// Duplicate/rapid order submission within `min_order_interval_ns`.
    #[error("order throttled for {instrument}: elapsed {elapsed_ns}ns < min {min_interval_ns}ns")]
    Throttled {
        /// Instrument identifier.
        instrument: InstrumentId,
        /// Minimum required interval between submissions in nanoseconds.
        min_interval_ns: i64,
        /// Elapsed nanoseconds since previous submission.
        elapsed_ns: i64,
    },
}

fn start_unknown(unsure: &[InstrumentId]) -> String {
    if unsure.is_empty() {
        return String::new();
    }
    let names: Vec<_> = unsure.iter().map(ToString::to_string).collect();
    format!(
        " (no recent price from before today for {}, so a loss there counts from the cost or an \
         older price, whichever is worse, and a gain does not count)",
        names.join(", ")
    )
}

impl RiskRejectReason {
    /// Whether `text`, the reason of a refused order, says that a risk limit blocked it.
    #[must_use]
    pub fn is_limit(text: &str) -> bool {
        [
            "kill switch is armed",
            "symbol ",
            "order notional ",
            "projected position weight ",
            "today's loss of ",
            "order throttled ",
        ]
        .iter()
        .any(|start| text.starts_with(start))
    }

    /// The rule that refused the order, without the numbers of the one order, so that equal causes
    /// can be counted together.
    #[must_use]
    pub fn rule(&self) -> String {
        match self {
            Self::OrderNotionalExceeded { limit, .. } => {
                format!("order notional exceeds limit {limit}")
            }
            Self::PositionWeightExceeded { limit_pct, .. } => {
                format!("projected position weight exceeds limit {limit_pct}%")
            }
            Self::DailyLossExceeded { limit, .. } => {
                format!("daily P&L breached max daily loss {limit}")
            }
            Self::Throttled { instrument, .. } => format!("order throttled for {instrument}"),
            other => other.to_string(),
        }
    }
}

/// Errors returned by `stockwise-engine` components.
#[derive(Debug, Error)]
pub enum EngineError {
    /// Domain primitive invariant violation.
    #[error(transparent)]
    Types(#[from] TypesError),

    /// Event bus or clock invariant violation.
    #[error(transparent)]
    Bus(#[from] BusError),

    /// Pre-trade risk gate rejection.
    #[error("risk gate rejected order {client_order_id}: {reason}")]
    RiskRejected {
        /// Client order identifier.
        client_order_id: String,
        /// Typed rejection reason.
        reason: RiskRejectReason,
    },

    /// Invalid configuration or indicator/strategy parameter.
    #[error("invalid parameter {name}: {detail}")]
    InvalidParameter {
        /// Parameter name.
        name: &'static str,
        /// Human-readable error detail.
        detail: String,
    },

    /// Strategy specification failed validation or lookup.
    #[error("invalid strategy spec: {0}")]
    InvalidStrategySpec(String),

    /// Corporate-event calendar file or entry failed validation.
    #[error("invalid corporate events: {0}")]
    InvalidCorporateEvents(String),

    /// Inline TOML strategy parsing failure.
    #[error("failed to parse TOML strategy: {0}")]
    TomlInlineParse(#[from] toml::de::Error),

    /// File-backed TOML strategy parsing failure.
    #[error("failed to parse TOML strategy file {path}: {source}")]
    TomlParse {
        /// Source file path.
        path: String,
        /// Underlying TOML decode error.
        source: toml::de::Error,
    },

    /// The strategy file was written for a newer version.
    #[error(
        "the strategy file {path} has format {found}, but this version reads up to {supported}; update stockwise"
    )]
    NewerStrategyFile {
        /// Source file path.
        path: String,
        /// Format named in the file.
        found: i64,
        /// Newest format this version knows.
        supported: i64,
    },

    /// Filesystem I/O failure.
    #[error("I/O error on {path}: {source}")]
    Io {
        /// Target path.
        path: String,
        /// Underlying OS error.
        source: std::io::Error,
    },

    /// SQLite persistence failure.
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// The paper ledger was written by a newer version, which may store what this one would miss.
    #[error(
        "the paper ledger has format {found}, but this version reads up to {supported}; update stockwise"
    )]
    NewerPaperLedger {
        /// Format found in the file.
        found: i64,
        /// Newest format this version knows.
        supported: i64,
    },

    /// The signal log was written by a newer version, which may store what this one would miss.
    #[error(
        "the signal log has format {found}, but this version reads up to {supported}; update stockwise"
    )]
    NewerSignalLog {
        /// Format found in the file.
        found: i64,
        /// Newest format this version knows.
        supported: i64,
    },

    /// The saved screens were written by a newer version.
    #[error(
        "the saved screens have format {found}, but this version reads up to {supported}; update stockwise"
    )]
    NewerScreens {
        /// Format found in the file.
        found: i64,
        /// Newest format this version knows.
        supported: i64,
    },

    /// The notes of `alert check` were written by a newer version.
    #[error(
        "the notes about alerts have format {found}, but this version reads up to {supported}; update stockwise"
    )]
    NewerAlertNotes {
        /// Format found in the file.
        found: i64,
        /// Newest format this version knows.
        supported: i64,
    },

    /// The paper ledger was written by an older version. Only commands that write it update it.
    #[error(
        "the paper ledger has format {found}, and this version reads {current}; \
         `stockwise order positions` updates it"
    )]
    OlderPaperLedger {
        /// Format found in the file.
        found: i64,
        /// Format this version writes.
        current: i64,
    },

    /// An account of an earlier format is only changed once a copy of it is saved.
    #[error(
        "the paper account has format {format} and this version needs {current}, but a copy could \
         not be saved first at {path}: {why}. The account was not changed"
    )]
    PaperCopy {
        /// Format of the account.
        format: i64,
        /// Format this version writes.
        current: i64,
        /// Where the copy was to be.
        path: String,
        /// What went wrong.
        why: String,
    },

    /// SQLite cannot create its files beside the account.
    #[error("the folder {path} cannot be written: {source}. The paper account was not changed")]
    PaperFolder {
        /// The folder of the account.
        path: String,
        /// Underlying OS error.
        source: std::io::Error,
    },

    /// JSON serialization/deserialization failure.
    #[error("JSON serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    /// Currency mismatch between position/fill/cash operations.
    #[error("currency mismatch: expected {expected}, got {actual}")]
    CurrencyMismatch {
        /// Expected currency.
        expected: Currency,
        /// Actual currency.
        actual: Currency,
    },

    /// The price feed quotes a share in another unit than it was booked in.
    #[error("{0}")]
    CurrencyChanged(String),

    /// Insufficient cash balance for a fill or withdrawal.
    #[error("insufficient {currency} cash: available {available}, required {required}")]
    InsufficientCash {
        /// Settlement currency.
        currency: Currency,
        /// Available cash balance.
        available: Decimal,
        /// Required cash amount.
        required: Decimal,
    },

    /// Short-selling attempted while `allow_short` is disabled.
    #[error("short selling is not allowed for {0}")]
    ShortNotAllowed(InstrumentId),

    /// Required mark or reference price is absent.
    #[error("missing reference price for {0}")]
    MissingReferencePrice(InstrumentId),

    /// A holding has no price, so the loss and weight limits cannot be checked.
    #[error(
        "{instrument} is held but has no price, so orders that add risk in its currency are refused. If its symbol no longer exists, `stockwise order {close} {typed} {qty} --limit PRICE` closes it at your own price, and if it has a new symbol, `stockwise order rename` moves it there"
    )]
    UnpricedHolding {
        /// The holding.
        instrument: InstrumentId,
        /// The side that closes it, as typed in the command.
        close: &'static str,
        /// Its symbol as typed in the command.
        typed: String,
        /// Units held.
        qty: Decimal,
    },

    /// The price of a holding can be one of a new share while the account still has the old ones, or the other way
    /// round, so it does not say what the holding is worth.
    #[error(
        "its price has jumped, and it is not known yet whether it was split. Try again in a moment"
    )]
    SplitUnknown,

    /// Adverse slippage produced a non-positive or overflowing execution price.
    #[error("invalid fill price after {slippage_bps} bps slippage on {side:?} at {price}")]
    InvalidSlippage {
        /// Order side.
        side: Side,
        /// Base price.
        price: Decimal,
        /// Configured slippage in basis points.
        slippage_bps: Decimal,
    },

    /// Attempted to cancel or amend an unknown order.
    #[error("order not found: {0}")]
    OrderNotFound(String),

    /// Live execution attempted without explicit dual confirmation flags.
    #[error("live execution blocked: requires both live=true and yes_live=true confirmation")]
    LiveNotConfirmed,

    /// Upstream live venue router error.
    #[error("venue error: {0}")]
    VenueError(String),

    /// Checked decimal arithmetic overflow.
    #[error("decimal overflow during {0}")]
    Overflow(&'static str),
}

impl EngineError {
    /// [`Self::UnpricedHolding`] for `position`.
    #[must_use]
    pub fn unpriced(position: &Position) -> Self {
        let (instrument, qty) = (position.instrument.clone(), position.net_qty());
        let name = instrument.to_string();
        Self::UnpricedHolding {
            typed: name.strip_prefix("AUTO:").unwrap_or(&name).to_string(),
            close: if qty.is_sign_negative() {
                "buy"
            } else {
                "sell"
            },
            qty: qty.abs().normalize(),
            instrument,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_risk_limit_is_told_apart_from_a_refusal() {
        use RiskRejectReason as R;
        let id: InstrumentId = "AAPL".parse().unwrap();
        let limits = [
            R::KillSwitchArmed,
            R::SymbolNotAllowed(id.clone()),
            R::OrderNotionalExceeded {
                notional: Decimal::TWO,
                limit: Decimal::ONE,
            },
            R::PositionWeightExceeded {
                projected_weight_pct: Decimal::TWO,
                limit_pct: Decimal::ONE,
            },
            R::DailyLossExceeded {
                daily_pnl: -Decimal::TWO,
                limit: Decimal::ONE,
                unsure: Vec::new(),
            },
            R::Throttled {
                instrument: id.clone(),
                min_interval_ns: 2,
                elapsed_ns: 1,
            },
        ];
        for reason in limits {
            assert!(R::is_limit(&reason.to_string()), "{reason}");
        }
        for other in [R::InvalidOrder("x".into()), R::MissingReferencePrice(id)] {
            assert!(!R::is_limit(&other.to_string()), "{other}");
        }
    }
}
