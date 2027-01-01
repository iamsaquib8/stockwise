//! What bars longer than a minute need to know of the calendar: which days make up a week, and how many
//! bars a year has. [`stockwise_bus::hours`] has the hours of the exchanges.

use crate::periods::{has_coins_and_shares, sets_calendar};
use crate::replay::TRADING_DAYS_PER_YEAR;
use std::collections::{BTreeMap, BTreeSet};
use stockwise_bus::hours::Hours;
use stockwise_types::{Bar, InstrumentId, MarketEvent};

const MINUTE_NS: i64 = 60 * 1_000_000_000;
const HOUR_NS: i64 = 60 * MINUTE_NS;
const DAY_NS: i64 = 24 * HOUR_NS;

/// A bar that spans more than this is at least a day.
pub(crate) const LONGEST_INTRADAY_BAR_NS: i64 = 2 * HOUR_NS;

/// The size of the bars that a strategy sees, or of the larger ones that a rule looks at with `on`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct BarSize {
    minutes: i64,
}

impl BarSize {
    /// The size without anything smaller.
    pub(crate) const SMALLEST: Self = Self { minutes: 1 };
    pub const DAY: Self = Self { minutes: 24 * 60 };
    pub const WEEK: Self = Self {
        minutes: 7 * 24 * 60,
    };
    /// Every size with its name, the smallest first.
    const NAMES: [(&'static str, Self); 7] = [
        ("1m", Self::SMALLEST),
        ("5m", Self { minutes: 5 }),
        ("15m", Self { minutes: 15 }),
        ("30m", Self { minutes: 30 }),
        ("1h", Self { minutes: 60 }),
        ("1d", Self::DAY),
        ("1w", Self::WEEK),
    ];

    /// The size for a name such as `1w`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        let found = Self::NAMES.into_iter().find(|(known, _)| *known == name);
        found.map(|(_, size)| size)
    }

    #[must_use]
    pub fn name(self) -> &'static str {
        let found = Self::NAMES.into_iter().find(|(_, size)| *size == self);
        found.map_or("1d", |(name, _)| name)
    }

    /// The names of the sizes above this one, such as "1d or 1w".
    pub(crate) fn larger_names(self) -> String {
        let larger = Self::NAMES.into_iter().filter(|(_, size)| *size > self);
        let names: Vec<_> = larger.map(|(name, _)| format!("`{name}`")).collect();
        match names.split_last() {
            Some((last, [])) => last.clone(),
            Some((last, others)) => format!("{} or {last}", others.join(", ")),
            None => String::new(),
        }
    }

    /// Whether it is shorter than a session.
    #[must_use]
    pub const fn is_intraday(self) -> bool {
        self.minutes < Self::DAY.minutes
    }

    pub(crate) const fn span_ns(self) -> i64 {
        self.minutes * MINUTE_NS
    }

    /// At most how many bars of size `base` one of this size has, for the symbols in `ids`.
    pub(crate) fn bars_of(self, base: Self, ids: &[InstrumentId]) -> usize {
        /// The longest session where the hours are not known, as in London.
        const LONG_SESSION_MIN: i64 = 510;
        let count = |n: i64| usize::try_from(n).unwrap_or(1).max(1);
        if self.is_intraday() {
            return count(self.minutes / base.minutes);
        }
        let coins = ids.iter().any(InstrumentId::is_crypto_pair);
        let days = match (self == Self::WEEK, coins) {
            (false, _) => 1,
            (true, false) => 5,
            (true, true) => 7,
        };
        if !base.is_intraday() {
            return days;
        }
        let each = ids.iter().map(|id| {
            let unknown = count(LONG_SESSION_MIN / base.minutes);
            Hours::of(id).map_or(unknown, |hours| hours.parts(base.span_ns()))
        });
        let each = each.max().unwrap_or(count(LONG_SESSION_MIN / base.minutes));
        days.saturating_mul(each)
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

/// Whether bars of one symbol that are a day long stand for weeks, such as weekly prices from a file. Most of
/// them then begin a week after the one before. Holidays move some, and a day has the next one much sooner.
fn weeks_apart<'a>(bars: impl Iterator<Item = &'a Bar>) -> bool {
    let mut last = BTreeMap::new();
    let mut gaps: Vec<i64> = bars
        .filter_map(|b| {
            let before = last.insert(&b.instrument, b.open_ts_ns)?;
            Some(b.open_ts_ns - before)
        })
        .collect();
    gaps.sort_unstable();
    gaps.get(gaps.len() / 2)
        .is_some_and(|gap| *gap > 5 * DAY_NS)
}

/// How many bars of the size of `events` a year has, for figures by the year. Daily and one-minute bars
/// count as 252, as they always did here. With coins and shares together, only the bars of shares count.
#[must_use]
pub fn bars_per_year(events: &[MarketEvent]) -> f64 {
    let both = has_coins_and_shares(events.iter().map(MarketEvent::instrument));
    let bars = || {
        events.iter().filter_map(move |event| match event {
            MarketEvent::Bar(bar) if sets_calendar(event, both) => Some(bar),
            _ => None,
        })
    };
    // The last part of a session, or a week with holidays, is shorter than the others.
    let span_ns = bars().map(|b| b.close_ts_ns - b.open_ts_ns + 1).max();
    let span_ns = span_ns.unwrap_or(0);
    if span_ns > DAY_NS + 1 || (span_ns > LONGEST_INTRADAY_BAR_NS && weeks_apart(bars())) {
        return 52.0;
    }
    if span_ns <= 2 * MINUTE_NS || span_ns > LONGEST_INTRADAY_BAR_NS {
        return TRADING_DAYS_PER_YEAR;
    }
    let ids: BTreeSet<&InstrumentId> = bars().map(|b| &b.instrument).collect();
    let of_year = |id: &InstrumentId| {
        let hours = Hours::of(id)?;
        let days = if hours.weekends {
            365.0
        } else {
            TRADING_DAYS_PER_YEAR
        };
        Some(days * hours.parts(span_ns) as f64)
    };
    ids.into_iter()
        .filter_map(of_year)
        .reduce(f64::max)
        .unwrap_or(TRADING_DAYS_PER_YEAR)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::DateTime;
    use stockwise_types::Price;

    fn at(time: &str) -> i64 {
        let time = DateTime::parse_from_rfc3339(time).unwrap();
        time.timestamp_nanos_opt().unwrap()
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

    #[test]
    fn weeks_of_one_day_each_are_no_days() {
        let price = Price::try_new(rust_decimal::Decimal::ONE).unwrap();
        let bar = |symbol: &str, day: i64| {
            let open_ts_ns = day * DAY_NS + 14 * HOUR_NS;
            MarketEvent::Bar(Bar {
                instrument: symbol.parse().unwrap(),
                open_ts_ns,
                close_ts_ns: open_ts_ns + 6 * HOUR_NS,
                open: price,
                high: price,
                low: price,
                close: price,
                volume: rust_decimal::Decimal::ONE,
            })
        };
        let both = |days: &[i64]| -> Vec<_> {
            let days = days.iter();
            days.flat_map(|d| [bar("AAPL", *d), bar("MSFT", *d)])
                .collect()
        };
        // Fridays, and a Thursday before a holiday.
        assert_eq!(bars_per_year(&both(&[1, 8, 14, 22, 29])), 52.0);
        // Days with weekends, and a share that did not trade for a month.
        assert_eq!(bars_per_year(&both(&[1, 4, 5, 6, 7, 8, 39])), 252.0);
        assert_eq!(bars_per_year(&both(&[1])), 252.0);
    }
}
