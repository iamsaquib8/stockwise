//! Cash dividends of a share.

use crate::InstrumentId;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// Cash paid for each share held over the last close before the ex-date.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dividend {
    /// The share that pays.
    pub instrument: InstrumentId,
    /// Start of the ex-date in UTC nanoseconds: after the last close with the dividend and no
    /// later than the open of the ex-date.
    pub ex_ns: i64,
    /// Cash per share, in the currency and the split adjustment of the bars it is saved with.
    pub amount: Decimal,
}
