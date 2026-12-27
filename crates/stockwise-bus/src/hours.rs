//! When the exchange of an instrument trades. Holidays and early closes are not considered.

use crate::TzRule;
use chrono::{DateTime, NaiveDate};
use std::ops::Range;
use stockwise_types::{Bar, InstrumentId, exchange_suffix};

const MINUTE_NS: i64 = 60 * 1_000_000_000;
const DAY_NS: i64 = 1_440 * MINUTE_NS;

/// Suffix of the exchange, such as `L` for `VOD.L` and `LON:VOD`.
fn suffix(instrument: &InstrumentId) -> Option<&str> {
    let after_dot = || Some(instrument.symbol().rsplit_once('.')?.1);
    exchange_suffix(instrument.venue()).or_else(after_dot)
}

/// A clock, and the minutes of its day at which trading begins and is over. The closing auction counts.
fn hours(instrument: &InstrumentId) -> Option<(TzRule, i64, i64)> {
    let east = TzRule::FixedMinutes;
    let at = |hour: i64, minute: i64| hour * 60 + minute;
    if instrument.is_crypto_pair() {
        return None;
    }
    if instrument.is_indian_market() {
        return Some((TzRule::IST, at(9, 15), at(15, 30)));
    }
    if instrument.is_us_listing() {
        return Some((TzRule::UsEastern, at(9, 30), at(16, 0)));
    }
    Some(match suffix(instrument)? {
        "L" => (TzRule::Eu(0), at(8, 0), at(16, 35)),
        "DE" | "PA" | "AS" | "BR" | "MI" | "MC" | "SW" | "ST" | "VI" | "HE" => {
            (TzRule::Eu(1), at(9, 0), at(17, 35))
        }
        "F" => (TzRule::Eu(1), at(8, 0), at(22, 0)),
        "CO" => (TzRule::Eu(1), at(9, 0), at(17, 0)),
        "OL" => (TzRule::Eu(1), at(9, 0), at(16, 30)),
        "TO" | "V" => (TzRule::UsEastern, at(9, 30), at(16, 0)),
        // Both move their hours, so that they close with New York.
        "SA" | "MX" => (TzRule::UsEastern, at(8, 0), at(16, 0)),
        "AX" => (TzRule::AuEastern, at(10, 0), at(16, 12)),
        // An hour late in summer, when nothing else closes either.
        "NZ" => (east(12 * 60), at(9, 0), at(17, 0)),
        "HK" => (east(8 * 60), at(9, 30), at(16, 10)),
        "SI" => (east(8 * 60), at(9, 0), at(17, 16)),
        "SS" | "SZ" => (east(8 * 60), at(9, 30), at(15, 0)),
        "TW" | "TWO" => (east(8 * 60), at(9, 0), at(13, 30)),
        "T" | "KS" | "KQ" => (east(9 * 60), at(9, 0), at(15, 30)),
        "JO" => (east(2 * 60), at(9, 0), at(17, 0)),
        "TA" => (east(2 * 60), at(9, 0), at(17, 25)),
        _ => return None,
    })
}

/// How far the clock of `zone` is ahead of UTC on `day`, counted from 1970-01-01.
fn offset_ns(zone: TzRule, day: i64) -> i64 {
    let date = i32::try_from(day)
        .ok()
        .and_then(NaiveDate::from_epoch_days)
        .unwrap_or_default();
    i64::from(zone.offset_on_local_date(date).local_minus_utc()) * 1_000_000_000
}

/// When regular trading in `instrument` begins and is over on `day`, counted from 1970-01-01, at its
/// exchange. `None` for coins, which never close, and where the hours are not known.
#[must_use]
pub fn session_ns(instrument: &InstrumentId, day: i64) -> Option<Range<i64>> {
    let (zone, open, close) = hours(instrument)?;
    let midnight = day.checked_mul(DAY_NS)?.checked_sub(offset_ns(zone, day))?;
    Some(midnight.checked_add(open * MINUTE_NS)?..midnight.checked_add(close * MINUTE_NS)?)
}

/// The clock that days are counted by: UTC, except in Australia and New Zealand, whose sessions run
/// through midnight UTC.
fn day_zone(instrument: &InstrumentId) -> TzRule {
    match suffix(instrument) {
        Some("AX") => TzRule::AuEastern,
        // Summer time does not matter: an hour more or less, the session stays within one day.
        Some("NZ") => TzRule::FixedMinutes(12 * 60),
        _ => TzRule::UTC,
    }
}

/// The day of the session that `ts_ns` falls in, counted from 1970-01-01.
#[must_use]
pub fn session_day(instrument: &InstrumentId, ts_ns: i64) -> i64 {
    let zone = day_zone(instrument);
    let offset = zone.offset_at(DateTime::from_timestamp_nanos(ts_ns));
    ts_ns
        .saturating_add(i64::from(offset.local_minus_utc()) * 1_000_000_000)
        .div_euclid(DAY_NS)
}

/// The date of [`session_day`].
#[must_use]
pub fn session_date(instrument: &InstrumentId, ts_ns: i64) -> NaiveDate {
    let day = i32::try_from(session_day(instrument, ts_ns)).unwrap_or_default();
    NaiveDate::from_epoch_days(day).unwrap_or_default()
}

/// When `day` begins for [`session_day`].
#[must_use]
pub fn day_start_ns(instrument: &InstrumentId, day: i64) -> i64 {
    day.saturating_mul(DAY_NS)
        .saturating_sub(offset_ns(day_zone(instrument), day))
}

/// How long after normal trading a closing price from India can still change. Since 7 December 2026 the
/// official close of large NSE shares comes from an auction. It takes orders until 15:40 and matches them
/// until 15:45, and free prices are up to 15 minutes late. The same for every Indian share and index,
/// whichever have the auction.
const INDIA_CLOSE_NS: i64 = 30 * MINUTE_NS;

/// From when on the closing price of the day that opened at `open_ns`, and whose normal trading ended at
/// `end_ns`, can be the official one. An answer from before that must not be taken for it.
#[must_use]
pub fn close_final_ns(instrument: &InstrumentId, open_ns: i64, end_ns: i64) -> i64 {
    // Without the hours of the session a day is said to end 24 hours after its open.
    let whole_day = end_ns.saturating_sub(open_ns) > DAY_NS / 2;
    if instrument.is_indian_market() && !whole_day {
        end_ns.saturating_add(INDIA_CLOSE_NS)
    } else {
        end_ns
    }
}

/// Whether the closing price of the daily `bar` can be the official one at `now_ns`.
#[must_use]
pub fn is_final_day(bar: &Bar, now_ns: i64) -> bool {
    close_final_ns(&bar.instrument, bar.open_ts_ns, bar.close_ts_ns) <= now_ns
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(symbol: &str) -> InstrumentId {
        symbol.parse().unwrap()
    }

    fn ns(at: &str) -> i64 {
        let at = DateTime::parse_from_rfc3339(at).unwrap();
        at.timestamp_nanos_opt().unwrap()
    }

    fn day(date: &str) -> i64 {
        ns(&format!("{date}T00:00:00Z")) / DAY_NS
    }

    #[test]
    fn a_close_in_india_is_final_after_the_auction_and_the_delay_of_the_prices() {
        let (open, end) = (ns("2026-12-28T03:45:00Z"), ns("2026-12-28T10:00:00Z"));
        let last = ns("2026-12-28T10:30:00Z");
        for symbol in ["INFY.NS", "NSE:INFY", "RELIANCE.BO", "^NSEI", "^BSESN"] {
            assert_eq!(close_final_ns(&id(symbol), open, end), last, "{symbol}");
        }
        for symbol in ["AAPL", "VOD.L", "BTC-USD"] {
            assert_eq!(close_final_ns(&id(symbol), open, end), end, "{symbol}");
        }
        // Without the hours of the session.
        assert_eq!(
            close_final_ns(&id("INFY.NS"), open, open + DAY_NS),
            open + DAY_NS
        );
    }

    #[test]
    fn sessions_follow_the_clock_of_the_exchange() {
        for (symbol, date, open, close) in [
            ("INFY.NS", "2026-07-01", "03:45", "10:00"),
            ("AAPL", "2026-01-15", "14:30", "21:00"),
            ("AAPL", "2026-07-01", "13:30", "20:00"),
            ("VOD.L", "2026-01-15", "08:00", "16:35"),
            ("LON:VOD", "2026-07-01", "07:00", "15:35"),
            ("SAP.DE", "2026-07-01", "07:00", "15:35"),
            ("7203.T", "2026-07-01", "00:00", "06:30"),
            ("BHP.AX", "2026-07-01", "00:00", "06:12"),
        ] {
            let at = |time: &str| ns(&format!("{date}T{time}:00Z"));
            let session = session_ns(&id(symbol), day(date));
            assert_eq!(session, Some(at(open)..at(close)), "{symbol} {date}");
        }
        assert_eq!(
            session_ns(&id("BHP.AX"), day("2026-01-15")),
            Some(ns("2026-01-14T23:00:00Z")..ns("2026-01-15T05:12:00Z"))
        );
        for symbol in ["BTC-USD", "BINANCE:BTCUSDT", "EURUSD=X"] {
            assert_eq!(session_ns(&id(symbol), day("2026-01-15")), None, "{symbol}");
        }
    }

    #[test]
    fn a_sydney_day_begins_before_midnight_utc() {
        let bhp = id("BHP.AX");
        // Monday, 5 January 2026 opens at 10:00 in Sydney, and Wednesday, 1 July too.
        for (open, date) in [
            ("2026-01-04T23:00:00Z", "2026-01-05"),
            ("2026-07-01T00:00:00Z", "2026-07-01"),
        ] {
            assert_eq!(session_day(&bhp, ns(open)), day(date));
            assert_eq!(session_date(&bhp, ns(open)).to_string(), date);
            let start = day_start_ns(&bhp, day(date));
            assert_eq!(session_day(&bhp, start), day(date));
            assert_eq!(session_day(&bhp, start - 1), day(date) - 1);
        }
        assert_eq!(
            day_start_ns(&id("AAPL"), day("2026-01-05")),
            ns("2026-01-05T00:00:00Z")
        );
    }
}
