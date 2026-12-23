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
    /// later than the open of the ex-date. Assumes the same kind of stamp as the bars it is saved
    /// with: if one source stamps the session open, both do. A minute bar is compared with it to
    /// the nanosecond and a daily bar by its UTC day, so mixed stamps would pay on a wrong bar.
    pub ex_ns: i64,
    /// Cash per share, in the currency and the split adjustment of the bars it is saved with.
    pub amount: Decimal,
}
