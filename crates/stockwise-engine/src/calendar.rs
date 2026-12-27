//! When exchanges trade, as far as bars longer than a minute need it: where a session begins, which
//! days make up a week, and how many bars a year has.

use crate::replay::TRADING_DAYS_PER_YEAR;
use chrono::{DateTime, Datelike, Weekday};
use std::collections::BTreeSet;
use stockwise_bus::TzRule;
use stockwise_types::{Bar, InstrumentId, MarketEvent, exchange_suffix};

const MINUTE_NS: i64 = 60 * 1_000_000_000;
const HOUR_NS: i64 = 60 * MINUTE_NS;
const DAY_NS: i64 = 24 * HOUR_NS;

/// A bar that spans more than this is at least a day.
pub(crate) const LONGEST_INTRADAY_BAR_NS: i64 = 2 * HOUR_NS;

/// The regular session of an exchange, on its own clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hours {
    /// The clock of the exchange.
    pub tz: TzRule,
    /// Minutes from midnight to the open.
    pub open_min: i64,
    /// Minutes from the open to the close of a full day, breaks included.
    pub len_min: i64,
    /// A break at noon, in minutes after the open.
    pub pause: Option<(i64, i64)>,
    /// Whether it also trades on Saturday and Sunday.
    pub weekends: bool,
}

impl Hours {
    /// The regular hours of the exchange of `id`. `None` where they are not known here for sure, for
    /// example because the clocks change by rules that [`TzRule`] does not have.
    #[must_use]
    pub fn of(id: &InstrumentId) -> Option<Self> {
        let at = |tz, (hour, minute): (i64, i64), len_min| {
            Some(Self {
                tz,
                open_min: hour * 60 + minute,
                len_min,
                pause: None,
                weekends: false,
            })
        };
        let with_break = |hours: Option<Self>, from, to| {
            Some(Self {
                pause: Some((from, to)),
                ..hours?
            })
        };
        if id.is_crypto_pair() {
            return Some(Self {
                tz: TzRule::UTC,
                open_min: 0,
                len_min: 24 * 60,
                pause: None,
                weekends: true,
            });
        }
        if id.is_us_listing() {
            return at(TzRule::UsEastern, (9, 30), 390);
        }
        if id.is_indian_market() {
            return at(TzRule::IST, (9, 15), 375);
        }
        let by_name = || Some(id.symbol().rsplit_once('.')?.1);
        let suffix = match id.symbol() {
            "^FTSE" => Some("L"),
            "^GDAXI" => Some("DE"),
            "^AXJO" => Some("AX"),
            "^N225" => Some("T"),
            "^HSI" => Some("HK"),
            _ => exchange_suffix(id.venue()).or_else(by_name),
        };
        match suffix? {
            "TO" | "V" => at(TzRule::UsEastern, (9, 30), 390),
            "L" => at(TzRule::Eu(0), (8, 0), 510),
            "DE" | "PA" | "AS" | "BR" | "MI" | "MC" | "SW" | "ST" | "HE" | "VI" => {
                at(TzRule::Eu(1), (9, 0), 510)
            }
            "CO" => at(TzRule::Eu(1), (9, 0), 480),
            "OL" => at(TzRule::Eu(1), (9, 0), 450),
            "AX" => at(TzRule::AuEastern, (10, 0), 360),
            "HK" => with_break(at(TzRule::FixedMinutes(480), (9, 30), 390), 150, 210),
            "SS" | "SZ" => with_break(at(TzRule::FixedMinutes(480), (9, 30), 330), 120, 210),
            "SI" => at(TzRule::FixedMinutes(480), (9, 0), 480),
            "TW" | "TWO" => at(TzRule::FixedMinutes(480), (9, 0), 270),
            "T" => with_break(at(TzRule::FixedMinutes(540), (9, 0), 390), 150, 210),
            "KS" | "KQ" => at(TzRule::FixedMinutes(540), (9, 0), 390),
            "JO" => at(TzRule::FixedMinutes(120), (9, 0), 480),
            _ => None,
        }
    }

    /// The day at the exchange, counted from 1970-01-01.
    #[must_use]
    pub fn day(&self, ts_ns: i64) -> i64 {
        let offset = self.tz.offset_at(DateTime::from_timestamp_nanos(ts_ns));
        let local = ts_ns + i64::from(offset.local_minus_utc()) * 1_000_000_000;
        local.div_euclid(DAY_NS)
    }

    /// Open and close of a full session on `day`, or `None` on a weekend. Holidays are not known.
    #[must_use]
    pub fn on_day(&self, day: i64) -> Option<(i64, i64)> {
        let date = DateTime::from_timestamp_nanos(day * DAY_NS).date_naive();
        if !self.weekends && matches!(date.weekday(), Weekday::Sat | Weekday::Sun) {
            return None;
        }
        let offset = i64::from(self.tz.offset_on_local_date(date).local_minus_utc());
        let open = day * DAY_NS + self.open_min * MINUTE_NS - offset * 1_000_000_000;
        Some((open, open + self.len_min * MINUTE_NS))
    }

    /// Start and end of the part of `span_ns` that `ts_ns` falls in, when a session is cut into such
    /// parts from its open on. The last one ends with the session. `None` outside of the hours.
    #[must_use]
    pub fn part(&self, ts_ns: i64, span_ns: i64) -> Option<(i64, i64)> {
        let (open, close) = self.on_day(self.day(ts_ns))?;
        if span_ns <= 0 || !(open..close).contains(&ts_ns) {
            return None;
        }
        let start = open + (ts_ns - open).div_euclid(span_ns) * span_ns;
        Some((start, (start + span_ns).min(close)))
    }

    /// How many bars of `span_ns` a year has.
    fn bars_per_year(&self, span_ns: i64) -> f64 {
        let days = if self.weekends {
            365.0
        } else {
            TRADING_DAYS_PER_YEAR
        };
        let span_min = (span_ns / MINUTE_NS).max(1);
        // Parts that lie in the break have no bar.
        let trades = |start: i64| {
            let end = (start + span_min).min(self.len_min);
            self.pause.is_none_or(|(from, to)| start < from || end > to)
        };
        let starts = (0..self.len_min).step_by(usize::try_from(span_min).unwrap_or(1));
        days * starts.filter(|start| trades(*start)).count() as f64
    }
}

/// The date a daily bar trades on, counted from 1970-01-01. Sydney and Auckland open on the evening
/// before in UTC, and some sources stamp Indian bars at midnight in India.
#[must_use]
pub fn trading_day(id: &InstrumentId, open_ns: i64) -> i64 {
    let shift = if id.is_indian_market() {
        5 * HOUR_NS + 30 * MINUTE_NS
    } else {
        4 * HOUR_NS
    };
    open_ns.saturating_add(shift).div_euclid(DAY_NS)
}

/// The first day of the trading week of `day`: Monday for coins. For shares it is Saturday, so that a
/// week is over with the close on Friday. A rare session on a weekend belongs to the days after it.
#[must_use]
pub fn week_start(id: &InstrumentId, day: i64) -> i64 {
    // 1970-01-01 was a Thursday.
    let first = if id.is_crypto_pair() { 4 } else { 2 };
    first + (day - first).div_euclid(7) * 7
}

/// Whether `bar` holds several days.
#[must_use]
pub const fn is_long(bar: &Bar) -> bool {
    // A daily bar of a file can last until the same time of the next day.
    bar.close_ts_ns - bar.open_ts_ns > DAY_NS
}

/// How many bars of the size of `events` a year has, for figures by the year. Daily and one-minute bars
/// count as 252, as they always did here.
#[must_use]
pub fn bars_per_year(events: &[MarketEvent]) -> f64 {
    let bars = || {
        events.iter().filter_map(|event| match event {
            MarketEvent::Bar(bar) => Some(bar),
            _ => None,
        })
    };
    // The last part of a session, or a week with holidays, is shorter than the others.
    let span_ns = bars().map(|b| b.close_ts_ns - b.open_ts_ns + 1).max();
    let span_ns = span_ns.unwrap_or(0);
    if span_ns > DAY_NS + 1 {
        return 52.0;
    }
    if span_ns <= 2 * MINUTE_NS || span_ns > LONGEST_INTRADAY_BAR_NS {
        return TRADING_DAYS_PER_YEAR;
    }
    let ids: BTreeSet<&InstrumentId> = bars().map(|b| &b.instrument).collect();
    ids.into_iter()
        .filter_map(|id| Some(Hours::of(id)?.bars_per_year(span_ns)))
        .reduce(f64::max)
        .unwrap_or(TRADING_DAYS_PER_YEAR)
}

#[cfg(test)]
mod tests {
    use super::*;
    use stockwise_types::Price;

    fn at(time: &str) -> i64 {
        let time = DateTime::parse_from_rfc3339(time).unwrap();
        time.timestamp_nanos_opt().unwrap()
    }

    fn hour(symbol: &str, time: &str) -> Option<(i64, i64)> {
        let id: InstrumentId = symbol.parse().unwrap();
        Hours::of(&id).unwrap().part(at(time), HOUR_NS)
    }

    #[test]
    fn an_hour_begins_with_the_session_on_the_clock_of_the_exchange() {
        for (symbol, time, start, end) in [
            // Winter and summer in New York.
            ("AAPL", "2026-12-22T14:30:00Z", "14:30", "15:30"),
            ("AAPL", "2026-07-22T13:30:00Z", "13:30", "14:30"),
            ("AAPL", "2026-12-22T20:59:00Z", "20:30", "21:00"),
            ("RELIANCE.NS", "2026-12-22T04:44:00Z", "03:45", "04:45"),
            ("RELIANCE.NS", "2026-12-22T09:59:00Z", "09:45", "10:00"),
            ("VOD.L", "2026-12-22T08:00:00Z", "08:00", "09:00"),
            ("VOD.L", "2026-07-22T15:29:00Z", "15:00", "15:30"),
            ("BTC-USD", "2026-12-20T23:59:00Z", "23:00", "00:00"),
        ] {
            let (from, to) = hour(symbol, time).unwrap();
            let clock = |ns| {
                DateTime::from_timestamp_nanos(ns)
                    .format("%H:%M")
                    .to_string()
            };
            assert_eq!(
                (clock(from), clock(to)),
                (start.into(), end.into()),
                "{symbol} {time}"
            );
        }
        // Sydney opens on the evening before in UTC while its summer time lasts.
        let (from, _) = hour("BHP.AX", "2026-12-21T23:10:00Z").unwrap();
        assert_eq!(from, at("2026-12-21T23:00:00Z"));
        let (from, _) = hour("BHP.AX", "2026-07-22T00:10:00Z").unwrap();
        assert_eq!(from, at("2026-07-22T00:00:00Z"));
    }

    #[test]
    fn nothing_outside_of_the_session_is_part_of_an_hour() {
        // The closing price as a minute of its own, before the open, and a Saturday.
        assert_eq!(hour("AAPL", "2026-12-22T21:00:00Z"), None);
        assert_eq!(hour("AAPL", "2026-12-22T14:29:00Z"), None);
        assert_eq!(hour("AAPL", "2026-12-19T15:00:00Z"), None);
        for unknown in ["TEVA.TA", "FNZ.NZ", "PETR4.SA"] {
            assert_eq!(Hours::of(&unknown.parse().unwrap()), None, "{unknown}");
        }
    }

    #[test]
    fn a_week_of_shares_ends_on_friday_and_one_of_coins_on_sunday() {
        let week = |symbol: &str, time: &str| {
            let id: InstrumentId = symbol.parse().unwrap();
            week_start(&id, trading_day(&id, at(time)))
        };
        // Monday morning in Sydney is Sunday in UTC, and midnight in India is the day before.
        for (symbol, monday, friday) in [
            ("AAPL", "2026-12-14T14:30:00Z", "2026-12-18T14:30:00Z"),
            ("BHP.AX", "2026-12-13T23:00:00Z", "2026-12-17T23:00:00Z"),
            ("INFY.NS", "2026-12-13T18:30:00Z", "2026-12-18T03:45:00Z"),
            ("VOD.L", "2026-12-14T08:00:00Z", "2026-12-18T08:00:00Z"),
        ] {
            assert_eq!(week(symbol, monday), week(symbol, friday), "{symbol}");
            assert_eq!(
                week(symbol, monday) + 7,
                week(symbol, "2026-12-21T09:00:00Z")
            );
        }
        // A session on a Sunday, as on Diwali, comes after Friday's close.
        let diwali = week("INFY.NS", "2026-11-08T12:45:00Z");
        assert_eq!(diwali, week("INFY.NS", "2026-11-09T03:45:00Z"));
        assert!(diwali > week("INFY.NS", "2026-11-06T03:45:00Z"));
        let sunday = week("BTC-USD", "2026-12-20T00:00:00Z");
        assert_eq!(sunday, week("BTC-USD", "2026-12-14T00:00:00Z"));
        assert!(sunday < week("BTC-USD", "2026-12-21T00:00:00Z"));
    }

    #[test]
    fn a_year_has_as_many_bars_as_its_sessions() {
        let price = Price::try_new(rust_decimal::Decimal::ONE).unwrap();
        let year = |symbol: &str, minutes: i64| {
            bars_per_year(&[MarketEvent::Bar(Bar {
                instrument: symbol.parse().unwrap(),
                open_ts_ns: 0,
                close_ts_ns: minutes * MINUTE_NS - 1,
                open: price,
                high: price,
                low: price,
                close: price,
                volume: rust_decimal::Decimal::ONE,
            })])
        };
        // As before, whatever the market.
        for symbol in ["AAPL", "INFY.NS", "BTC-USD"] {
            for minutes in [1, 375, 390, 24 * 60] {
                assert_eq!(year(symbol, minutes), 252.0, "{symbol} {minutes}");
            }
        }
        assert_eq!(year("AAPL", 60), 252.0 * 7.0);
        assert_eq!(year("AAPL", 5), 252.0 * 78.0);
        assert_eq!(year("INFY.NS", 15), 252.0 * 25.0);
        assert_eq!(year("INFY.NS", 30), 252.0 * 13.0);
        assert_eq!(year("VOD.L", 60), 252.0 * 9.0);
        assert_eq!(year("BHP.AX", 60), 252.0 * 6.0);
        assert_eq!(year("BTC-USD", 60), 365.0 * 24.0);
        // An hour at noon has no bar in Tokyo, and two halves of one in Hong Kong.
        assert_eq!(year("7203.T", 30), 252.0 * 11.0);
        assert_eq!(year("0005.HK", 60), 252.0 * 7.0);
        assert_eq!(year("0005.HK", 5), 252.0 * 66.0);
        assert_eq!(year("600519.SS", 15), 252.0 * 16.0);
        assert_eq!(year("AAPL", 5 * 24 * 60 - 1_050), 52.0);
        assert_eq!(bars_per_year(&[]), 252.0);
    }
}
