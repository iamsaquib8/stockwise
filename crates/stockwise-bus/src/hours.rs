//! When the exchange of an instrument trades. Holidays and early closes are not considered.

use crate::TzRule;
use chrono::{DateTime, Datelike, NaiveDate, Weekday};
use std::ops::Range;
use stockwise_types::{Bar, InstrumentId, exchange_suffix};

const MINUTE_NS: i64 = 60 * 1_000_000_000;
const DAY_NS: i64 = 1_440 * MINUTE_NS;

/// Suffix of the exchange, such as `L` for `VOD.L` and `LON:VOD`.
fn suffix(instrument: &InstrumentId) -> Option<&str> {
    let after_dot = || Some(instrument.symbol().rsplit_once('.')?.1);
    exchange_suffix(instrument.venue()).or_else(after_dot)
}

/// What is known of an exchange, in minutes of its own day.
struct Exchange {
    zone: TzRule,
    open: i64,
    /// When trading is over, the closing auction included.
    close: i64,
    /// The exact times of the trading before that auction, or `None` where the times above are only
    /// wide enough to hold the session.
    exact: Option<Exact>,
}

struct Exact {
    /// When trading ends and the closing auction may begin.
    end: i64,
    /// The break at noon.
    pause: Option<(i64, i64)>,
}

/// The one table of the hours of exchanges.
fn exchange(instrument: &InstrumentId) -> Option<Exchange> {
    let east = TzRule::FixedMinutes;
    let at = |hour: i64, minute: i64| hour * 60 + minute;
    let rough = |zone, open, close| Exchange {
        zone,
        open,
        close,
        exact: None,
    };
    let exact = |zone, open, end, close| Exchange {
        exact: Some(Exact { end, pause: None }),
        ..rough(zone, open, close)
    };
    let with_break = |zone, open, pause, end, close| Exchange {
        exact: Some(Exact {
            end,
            pause: Some(pause),
        }),
        ..rough(zone, open, close)
    };
    if instrument.is_crypto_pair() {
        return None;
    }
    if instrument.is_indian_market() {
        return Some(exact(TzRule::IST, at(9, 15), at(15, 30), at(15, 30)));
    }
    if instrument.is_us_listing() {
        return Some(exact(TzRule::UsEastern, at(9, 30), at(16, 0), at(16, 0)));
    }
    Some(match suffix(instrument)? {
        "L" => exact(TzRule::Eu(0), at(8, 0), at(16, 30), at(16, 35)),
        "DE" | "PA" | "AS" | "BR" | "MI" | "MC" | "SW" | "ST" | "VI" | "HE" => {
            exact(TzRule::Eu(1), at(9, 0), at(17, 30), at(17, 35))
        }
        "F" => rough(TzRule::Eu(1), at(8, 0), at(22, 0)),
        "CO" => exact(TzRule::Eu(1), at(9, 0), at(17, 0), at(17, 0)),
        "OL" => exact(TzRule::Eu(1), at(9, 0), at(16, 30), at(16, 30)),
        "TO" | "V" => exact(TzRule::UsEastern, at(9, 30), at(16, 0), at(16, 0)),
        "SA" | "MX" => rough(TzRule::UsEastern, at(8, 0), at(16, 0)),
        "AX" => exact(TzRule::AuEastern, at(10, 0), at(16, 0), at(16, 12)),
        "NZ" => rough(east(12 * 60), at(9, 0), at(17, 0)),
        "HK" => {
            let noon = (at(12, 0), at(13, 0));
            with_break(east(8 * 60), at(9, 30), noon, at(16, 0), at(16, 10))
        }
        "SI" => exact(east(8 * 60), at(9, 0), at(17, 0), at(17, 16)),
        "SS" | "SZ" => {
            let noon = (at(11, 30), at(13, 0));
            with_break(east(8 * 60), at(9, 30), noon, at(15, 0), at(15, 0))
        }
        "TW" | "TWO" => exact(east(8 * 60), at(9, 0), at(13, 30), at(13, 30)),
        "T" => {
            let noon = (at(11, 30), at(12, 30));
            with_break(east(9 * 60), at(9, 0), noon, at(15, 30), at(15, 30))
        }
        "KS" | "KQ" => exact(east(9 * 60), at(9, 0), at(15, 30), at(15, 30)),
        "JO" => exact(east(2 * 60), at(9, 0), at(17, 0), at(17, 0)),
        "TA" => rough(east(2 * 60), at(9, 0), at(17, 25)),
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
    let Exchange {
        zone, open, close, ..
    } = exchange(instrument)?;
    let midnight = day.checked_mul(DAY_NS)?.checked_sub(offset_ns(zone, day))?;
    Some(midnight.checked_add(open * MINUTE_NS)?..midnight.checked_add(close * MINUTE_NS)?)
}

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
    /// The regular hours of the exchange of `id`, without its closing auction. `None` where they are not
    /// known to the minute, for example because the clocks change by rules that [`TzRule`] does not have.
    #[must_use]
    pub fn of(id: &InstrumentId) -> Option<Self> {
        if id.is_crypto_pair() {
            return Some(Self {
                tz: TzRule::UTC,
                open_min: 0,
                len_min: 24 * 60,
                pause: None,
                weekends: true,
            });
        }
        // Indices that share the hours of an exchange and do not name it.
        let of_index = match id.symbol() {
            "^FTSE" => Some("FTSE.L"),
            "^GDAXI" => Some("GDAXI.DE"),
            "^AXJO" => Some("AXJO.AX"),
            "^N225" => Some("N225.T"),
            "^HSI" => Some("0001.HK"),
            _ => None,
        };
        let of_index = of_index.and_then(|symbol| symbol.parse().ok());
        let Exchange {
            zone, open, exact, ..
        } = exchange(of_index.as_ref().unwrap_or(id))?;
        let Exact { end, pause } = exact?;
        Some(Self {
            tz: zone,
            open_min: open,
            len_min: end - open,
            pause: pause.map(|(from, to)| (from - open, to - open)),
            weekends: false,
        })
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

    /// How many parts of `span_ns` a session has that hold any trading.
    #[must_use]
    pub fn parts(&self, span_ns: i64) -> usize {
        let span_min = (span_ns / MINUTE_NS).max(1);
        // Parts that lie in the break have no bar.
        let trades = |start: i64| {
            let end = (start + span_min).min(self.len_min);
            self.pause.is_none_or(|(from, to)| start < from || end > to)
        };
        let starts = (0..self.len_min).step_by(usize::try_from(span_min).unwrap_or(1));
        starts.filter(|start| trades(*start)).count()
    }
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

    fn hour(symbol: &str, time: &str) -> Option<(i64, i64)> {
        Hours::of(&id(symbol))
            .unwrap()
            .part(ns(time), 60 * MINUTE_NS)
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
            let clock = |at| {
                DateTime::from_timestamp_nanos(at)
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
        assert_eq!(from, ns("2026-12-21T23:00:00Z"));
        let (from, _) = hour("BHP.AX", "2026-07-22T00:10:00Z").unwrap();
        assert_eq!(from, ns("2026-07-22T00:00:00Z"));
    }

    #[test]
    fn nothing_outside_of_the_session_is_part_of_an_hour() {
        // The closing price as a minute of its own, before the open, and a Saturday.
        assert_eq!(hour("AAPL", "2026-12-22T21:00:00Z"), None);
        assert_eq!(hour("AAPL", "2026-12-22T14:29:00Z"), None);
        assert_eq!(hour("AAPL", "2026-12-19T15:00:00Z"), None);
        for unknown in ["TEVA.TA", "FNZ.NZ", "PETR4.SA", "AMXL.MX", "SAP.F"] {
            assert_eq!(Hours::of(&id(unknown)), None, "{unknown}");
        }
    }
}
