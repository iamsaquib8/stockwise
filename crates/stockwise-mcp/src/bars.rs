//! Whether saved bars are the latest there are.

use stockwise_types::Bar;
use stockwise_vault::SegmentKind;
use stockwise_venues::history::{days_between, session_date};

const MINUTE_NS: i64 = 60 * 1_000_000_000;
const HOUR_NS: i64 = 60 * MINUTE_NS;
const DAY_NS: i64 = 24 * HOUR_NS;

/// Whether no bar can have finished since `last`. A holiday counts as a trading day, so then the
/// venue is asked once too often.
pub(crate) fn is_latest(kind: SegmentKind, last: &Bar, now: i64) -> bool {
    if kind != SegmentKind::Bars1d {
        return now < last.close_ts_ns.saturating_add(MINUTE_NS);
    }
    let length = last.close_ts_ns - last.open_ts_ns;
    let mut next = last.open_ts_ns.saturating_add(DAY_NS);
    if last.instrument.is_crypto_pair() {
        return now < next.saturating_add(length);
    }
    while days_between(next - DAY_NS, next + DAY_NS).is_empty() {
        next += DAY_NS;
    }
    // Some saved daily bars span 24 hours; no session is longer than nine.
    now < next.saturating_add(length.min(9 * HOUR_NS))
}

/// Saved bars that are not the latest, with the reason there are no newer ones.
pub(crate) fn old_bars_note(last: &Bar, now: i64, why: &str) -> String {
    let days = (now - last.close_ts_ns).max(0) / DAY_NS;
    format!(
        "these are saved bars, not the latest: the last one is of {}, {days} days old. Newer ones could not be had: {why}",
        session_date(&last.instrument, last.open_ts_ns)
    )
}

/// The venue's own bars, when a session since the last one should have ended.
pub(crate) fn late_venue_note(last: &Bar) -> String {
    format!(
        "the last bar is of {}: the venue has no closing price for a later day yet, or the market was closed",
        session_date(&last.instrument, last.open_ts_ns)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use stockwise_types::Price;

    const SECOND_NS: i64 = 1_000_000_000;

    #[test]
    fn a_weekend_does_not_make_the_last_bar_old() {
        // Opened on Friday, 18 December 2026 at 14:30 UTC.
        const FRIDAY: i64 = 1_797_604_200 * SECOND_NS;
        let px = Price::try_new(dec!(1)).unwrap();
        let bar = |symbol: &str| Bar {
            instrument: symbol.parse().unwrap(),
            open_ts_ns: FRIDAY,
            close_ts_ns: FRIDAY + 6 * HOUR_NS,
            open: px,
            high: px,
            low: px,
            close: px,
            volume: dec!(1),
        };
        let latest = |symbol: &str, hours: i64| {
            is_latest(SegmentKind::Bars1d, &bar(symbol), FRIDAY + hours * HOUR_NS)
        };
        assert!(latest("AAPL", 3 * 24 + 5));
        assert!(!latest("AAPL", 3 * 24 + 7));
        assert!(!latest("BTC-USD", 3 * 24));
        let minutes = |ns| is_latest(SegmentKind::Bars1m, &bar("AAPL"), FRIDAY + 6 * HOUR_NS + ns);
        assert!(minutes(SECOND_NS) && !minutes(MINUTE_NS));
    }
}
