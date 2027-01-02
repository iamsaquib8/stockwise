//! Days on which an Indian share is locked at its price limit, found from its daily bars alone.
//!
//! Most shares on NSE and BSE may move by 2, 5, 10 or 20% from one close to the next day's prices. When all
//! want to buy and nobody sells, the share has one price the whole day, that of the upper limit. A buy could not have
//! been filled then, however large the volume. StockWise does not know the limit of a share: the lists belong to
//! the exchanges. So a day counts as locked only when its bar shows it, and else orders fill as always.
//!
//! The rule errs in two ways. It misses a day on which other prices traded before the share was locked. And it
//! names a day on which a share that hardly trades had one price by chance, less than one price step inside a
//! limit. See `docs/methodology.md`.

use crate::calendar::is_long;
use chrono::{Datelike, NaiveDate, Weekday};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use stockwise_bus::hours;
use stockwise_types::{Bar, InstrumentId, Price, Side};

/// The daily limits of shares, as parts of the close before.
const LIMITS: [Decimal; 4] = [dec!(0.02), dec!(0.05), dec!(0.10), dec!(0.20)];

/// How far outside a limit a price can lie because adjusted prices are rounded, as a part of it.
const ROUNDING: Decimal = dec!(0.0001);

/// What a daily bar says about the price limit of its share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitDay {
    /// Orders fill as always.
    Free,
    /// Locked at the upper limit: nobody sold more than traded, so a buy waits.
    Up,
    /// Locked at the lower limit: nobody bought, so a sale waits.
    Down,
    /// One price all day and away from the last known close, but a trading day may be missing between the two. So
    /// nobody can tell, and orders fill as always.
    Unsure,
}

impl LimitDay {
    /// Whether an order of `side` cannot fill on such a day.
    #[must_use]
    pub const fn stops(self, side: Side) -> bool {
        matches!(
            (self, side),
            (Self::Up, Side::Buy) | (Self::Down, Side::Sell)
        )
    }

    /// Judge a finished bar. `before` is the close before it and the day of that, counted as in
    /// [`hours::session_day`]. Only the bar of a whole day shows a limit.
    #[must_use]
    pub fn of(before: Option<(Decimal, i64)>, bar: &Bar) -> Self {
        match one_price(bar) {
            Some(price) if bar.volume > Decimal::ZERO && is_whole_day(bar) => {
                let day = hours::session_day(&bar.instrument, bar.open_ts_ns);
                Self::at(before, &bar.instrument, day, price)
            }
            _ => Self::Free,
        }
    }

    /// Judge a day on which `price` is the only one so far.
    #[must_use]
    pub fn at(before: Option<(Decimal, i64)>, id: &InstrumentId, day: i64, price: Price) -> Self {
        let Some((close, last_day)) = before.filter(|_| has_limits(id)) else {
            return Self::Free;
        };
        let price = price.as_decimal();
        // However cheap the share is, a price that stands still is at no limit.
        if price == close {
            return Self::Free;
        }
        let date = |day: i64| NaiveDate::from_epoch_days(i32::try_from(day).ok()?);
        let (Some(last), Some(date)) = (date(last_day), date(day)) else {
            return Self::Free;
        };
        if is_day_between(last, date) {
            return Self::Unsure;
        }
        // The limit was counted in steps of the price range that the share was in.
        let step = price_step(id, date, close);
        match LIMITS.iter().any(|part| is_at(close, price, *part, step)) {
            true if price > close => Self::Up,
            true => Self::Down,
            false => Self::Free,
        }
    }
}

/// The price of a bar that has only one.
pub(crate) fn one_price(bar: &Bar) -> Option<Price> {
    let same = bar.open == bar.high && bar.high == bar.low && bar.low == bar.close;
    same.then_some(bar.close)
}

/// Whether a bar has the whole session of one day, and not a part of it or a week. A daily bar can end when
/// trading ends or at the same time of the next day.
const fn is_whole_day(bar: &Bar) -> bool {
    const MOST_OF_IT_NS: i64 = 6 * 3_600 * 1_000_000_000;
    bar.close_ts_ns - bar.open_ts_ns >= MOST_OF_IT_NS && !is_long(bar)
}

/// Whether `price` is the last one that a share can have within `part` of `close`: less than one `step` inside
/// the exact limit.
fn is_at(close: Decimal, price: Decimal, part: Decimal, step: Decimal) -> bool {
    let (Some(way), Some(moved)) = (close.checked_mul(part), price.checked_sub(close)) else {
        return false;
    };
    // Never a whole step: outside the limit nobody could trade.
    let room = (close * ROUNDING).min(step / Decimal::TWO);
    let short_of = way - moved.abs();
    short_of >= -room && short_of < step
}

/// Whether an instrument can have a price limit: shares on NSE and BSE. An index has none.
#[must_use]
pub fn has_limits(id: &InstrumentId) -> bool {
    id.is_indian_market() && !id.symbol().starts_with('^')
}

/// Count `(upper_locked, lower_locked)` sessions across the trailing `window` consecutive
/// daily bar pairs (oldest first). Returns `(0, 0)` when `window == 0` or fewer than 2 bars
/// are given.
#[must_use]
pub fn locked_days_in(bars: &[Bar], window: usize) -> (usize, usize) {
    if window == 0 || bars.len() < 2 {
        return (0, 0);
    }
    let start = bars.len().saturating_sub(window.saturating_add(1));
    let mut upper = 0;
    let mut lower = 0;
    for pair in bars[start..].windows(2) {
        let last_day = hours::session_day(&pair[0].instrument, pair[0].open_ts_ns);
        match LimitDay::of(Some((pair[0].close.as_decimal(), last_day)), &pair[1]) {
            LimitDay::Up => upper += 1,
            LimitDay::Down => lower += 1,
            LimitDay::Free | LimitDay::Unsure => {}
        }
    }
    (upper, lower)
}

/// Total number of sessions locked at either the upper or lower price limit in the trailing
/// `window` sessions.
#[must_use]
pub fn total_locked_days(bars: &[Bar], window: usize) -> usize {
    let (up, down) = locked_days_in(bars, window);
    up + down
}

/// Whether there is a weekday between two sessions. It can be a holiday or a day that is missing.
fn is_day_between(before: NaiveDate, after: NaiveDate) -> bool {
    let between = before.iter_days().skip(1).take_while(|day| *day < after);
    let mut weekdays = between.filter(|day| !matches!(day.weekday(), Weekday::Sat | Weekday::Sun));
    weekdays.next().is_some()
}

/// The smallest change of a price of about `price` rupees on `day`.
///
/// Prices are adjusted for later splits, and the exchange went by the price of the day, so after a large split
/// this can be the step of another range.
fn price_step(id: &InstrumentId, day: NaiveDate, price: Decimal) -> Decimal {
    let since = |year, month, of_month| {
        NaiveDate::from_ymd_opt(year, month, of_month).is_some_and(|first| day >= first)
    };
    let is_bse = id.symbol().ends_with(".BO") || id.venue().starts_with("BSE");
    if is_bse {
        // News reports name the month only.
        let fine = since(2023, 3, 1) && price < dec!(100);
        return if fine { dec!(0.01) } else { dec!(0.05) };
    }
    if since(2024, 6, 10) && price < dec!(250) {
        return dec!(0.01);
    }
    if !since(2025, 4, 15) {
        return dec!(0.05);
    }
    match price {
        p if p <= dec!(1000) => dec!(0.05),
        p if p <= dec!(5000) => dec!(0.10),
        p if p <= dec!(10000) => dec!(0.50),
        p if p <= dec!(20000) => dec!(1),
        _ => dec!(5),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bar with these prices on `day`, from 09:15 to 15:30 in India.
    fn bar(symbol: &str, day: &str, [open, high, low, close]: [Decimal; 4]) -> Bar {
        let day: NaiveDate = day.parse().unwrap();
        let open_ts_ns = day.and_hms_opt(3, 45, 0).unwrap().and_utc();
        let open_ts_ns = open_ts_ns.timestamp_nanos_opt().unwrap();
        let price = |p| Price::try_new(p).unwrap();
        Bar {
            instrument: symbol.parse().unwrap(),
            open_ts_ns,
            close_ts_ns: open_ts_ns + 375 * 60_000_000_000 - 1,
            open: price(open),
            high: price(high),
            low: price(low),
            close: price(close),
            volume: dec!(1000),
        }
    }

    fn judge(before: &Bar, day: &Bar) -> LimitDay {
        let last = hours::session_day(&before.instrument, before.open_ts_ns);
        LimitDay::of(Some((before.close.as_decimal(), last)), day)
    }

    /// From a Tuesday to a Wednesday in 2026 with one price.
    fn moved(symbol: &str, from: Decimal, to: Decimal) -> LimitDay {
        on("2026-03-10", "2026-03-11", symbol, from, to)
    }

    fn on(before: &str, day: &str, symbol: &str, from: Decimal, to: Decimal) -> LimitDay {
        let before = bar(symbol, before, [from; 4]);
        judge(&before, &bar(symbol, day, [to; 4]))
    }

    #[test]
    fn a_day_with_one_price_at_a_limit_is_locked() {
        for (part, up, down) in [
            (2, dec!(510), dec!(490)),
            (5, dec!(525), dec!(475)),
            (10, dec!(550), dec!(450)),
            (20, dec!(600), dec!(400)),
        ] {
            let step = dec!(0.05);
            for symbol in ["ACME.NS", "ACME.BO", "NSE:ACME", "BSE_EQ:ACME"] {
                let to = |price| moved(symbol, dec!(500), price);
                assert_eq!(to(up), LimitDay::Up, "{part}% {symbol}");
                assert_eq!(to(down), LimitDay::Down, "{part}% {symbol}");
                // One step inside another order would have been possible, and outside no price was.
                for price in [up - step, up + step, down - step, down + step] {
                    assert_eq!(to(price), LimitDay::Free, "{part}% {symbol} {price}");
                }
            }
        }
        // 5% of 333.35 is 16.6675, so the last price inside is 350.00.
        assert_eq!(moved("A.NS", dec!(333.35), dec!(350)), LimitDay::Up);
        assert_eq!(moved("A.NS", dec!(333.35), dec!(316.70)), LimitDay::Down);
        assert_eq!(moved("A.NS", dec!(500), dec!(515)), LimitDay::Free);
    }

    #[test]
    fn a_limit_stops_only_the_side_that_found_nobody() {
        use {LimitDay as D, Side as S};
        assert!(D::Up.stops(S::Buy) && !D::Up.stops(S::Sell));
        assert!(D::Down.stops(S::Sell) && !D::Down.stops(S::Buy));
        for day in [D::Free, D::Unsure] {
            assert!(!day.stops(S::Buy) && !day.stops(S::Sell));
        }
    }

    /// With steps of 0.05 a share at 2 rupees that rises by one of them has moved by 2.5%.
    #[test]
    fn a_cheap_share_is_not_locked_by_standing_still_or_by_one_step() {
        let old = |from, to| on("2020-03-10", "2020-03-11", "A.NS", from, to);
        let new = |from, to| moved("A.NS", from, to);
        for (price, step) in [(dec!(2), dec!(0.05)), (dec!(10), dec!(0.05))] {
            for to in [price, price + step, price - step] {
                assert_eq!(old(price, to), LimitDay::Free, "{price} {to}");
            }
        }
        for price in [dec!(2), dec!(10)] {
            for to in [price, price + dec!(0.01), price - dec!(0.01)] {
                assert_eq!(new(price, to), LimitDay::Free, "{price} {to}");
            }
        }
        // 5% of 2 rupees are two steps then, and ten now.
        assert_eq!(old(dec!(2), dec!(2.10)), LimitDay::Up);
        assert_eq!(new(dec!(2), dec!(2.10)), LimitDay::Up);
        assert_eq!(new(dec!(2), dec!(2.06)), LimitDay::Free);
        assert_eq!(new(dec!(2), dec!(2.04)), LimitDay::Up, "2%");
        // 2% of 10 rupees.
        assert_eq!(old(dec!(10), dec!(9.80)), LimitDay::Down);
    }

    #[test]
    fn only_a_bar_that_shows_it_counts() {
        let before = bar("A.NS", "2026-03-10", [dec!(500); 4]);
        let day = |prices| bar("A.NS", "2026-03-11", prices);
        let at = |day: &Bar| judge(&before, day);
        let up = dec!(525);
        assert_eq!(at(&day([up; 4])), LimitDay::Up);
        // Locked later in the day, or only at its open.
        let later = day([dec!(505), up, dec!(505), up]);
        let first = day([up, up, dec!(520), dec!(521)]);
        assert_eq!((at(&later), at(&first)), (LimitDay::Free, LimitDay::Free));
        let idle = Bar {
            volume: Decimal::ZERO,
            ..day([up; 4])
        };
        assert_eq!(at(&idle), LimitDay::Free);
        assert_eq!(LimitDay::of(None, &day([up; 4])), LimitDay::Free);
        // An hour, and a week that ends on Friday.
        let hour = Bar {
            close_ts_ns: idle.open_ts_ns + 3_600_000_000_000,
            ..day([up; 4])
        };
        let week = Bar {
            close_ts_ns: idle.close_ts_ns + 2 * 86_400_000_000_000,
            ..day([up; 4])
        };
        assert_eq!((at(&hour), at(&week)), (LimitDay::Free, LimitDay::Free));
    }

    #[test]
    fn a_day_that_may_be_missing_leaves_it_open() {
        let to = |before, day| on(before, day, "A.NS", dec!(500), dec!(525));
        assert_eq!(to("2026-03-13", "2026-03-16"), LimitDay::Up, "a weekend");
        assert_eq!(to("2026-03-10", "2026-03-12"), LimitDay::Unsure);
        assert_eq!(to("2026-03-12", "2026-03-16"), LimitDay::Unsure);
        let still = on("2026-03-10", "2026-03-12", "A.NS", dec!(500), dec!(500));
        assert_eq!(still, LimitDay::Free);
    }

    #[test]
    fn shares_without_such_limits_are_never_locked() {
        for symbol in ["AAPL", "VOD.L", "^NSEI", "^BSESN", "BTC-USD"] {
            assert_eq!(
                moved(symbol, dec!(500), dec!(525)),
                LimitDay::Free,
                "{symbol}"
            );
        }
    }

    /// Three days in a row, with a split of 10 to 1 between the second and the third: in adjusted prices each
    /// is 5% above the one before, but for rounding.
    #[test]
    fn days_in_a_row_are_locked_also_over_a_split() {
        let closes = [
            dec!(100),
            dec!(105),
            dec!(110.25),
            dec!(115.76),
            dec!(115.76),
        ];
        let days = [
            "2026-03-09",
            "2026-03-10",
            "2026-03-11",
            "2026-03-12",
            "2026-03-13",
        ];
        let bars: Vec<Bar> = days
            .iter()
            .zip(closes)
            .map(|(day, close)| bar("A.NS", day, [close; 4]))
            .collect();
        let found: Vec<_> = bars.windows(2).map(|w| judge(&w[0], &w[1])).collect();
        assert_eq!(
            found,
            [LimitDay::Up, LimitDay::Up, LimitDay::Up, LimitDay::Free]
        );
        // As traded 1157.625 is 1157.60 with steps of 0.10, and adjusted that is 115.76.
        // More decimals than a price step has come from the adjusting.
        assert_eq!(moved("A.NS", dec!(33.333333), dec!(35)), LimitDay::Up);
    }

    #[test]
    fn the_step_is_that_of_the_day_the_exchange_and_the_price() {
        let step = |symbol: &str, day: &str, price| {
            price_step(&symbol.parse().unwrap(), day.parse().unwrap(), price)
        };
        for (day, price, want) in [
            ("2024-06-09", dec!(249), dec!(0.05)),
            ("2024-06-10", dec!(249), dec!(0.01)),
            ("2024-06-10", dec!(250), dec!(0.05)),
            ("2025-04-14", dec!(30000), dec!(0.05)),
            ("2025-04-15", dec!(249.99), dec!(0.01)),
            ("2025-04-15", dec!(1000), dec!(0.05)),
            ("2025-04-15", dec!(1000.05), dec!(0.10)),
            ("2025-04-15", dec!(5000), dec!(0.10)),
            ("2025-04-15", dec!(10000), dec!(0.50)),
            ("2025-04-15", dec!(20000), dec!(1)),
            ("2025-04-15", dec!(20001), dec!(5)),
        ] {
            assert_eq!(step("A.NS", day, price), want, "{day} {price}");
        }
        assert_eq!(step("A.BO", "2023-02-28", dec!(99)), dec!(0.05));
        assert_eq!(step("BSE:A", "2023-03-01", dec!(99)), dec!(0.01));
        assert_eq!(step("A.BO", "2026-03-01", dec!(3000)), dec!(0.05));
    }

    #[test]
    fn locked_days_counts_upper_and_lower_circuits_within_window() {
        let days = [
            ("2026-03-09", dec!(100)),
            ("2026-03-10", dec!(105)),    // +5% up
            ("2026-03-11", dec!(99.75)),  // -5% down
            ("2026-03-12", dec!(104.74)), // ~+5% up
            ("2026-03-13", dec!(104.74)), // flat (free)
        ];
        let bars: Vec<Bar> = days
            .iter()
            .map(|(day, px)| bar("500325.BO", day, [*px; 4]))
            .collect();
        assert_eq!(locked_days_in(&[], 20), (0, 0));
        assert_eq!(locked_days_in(&bars[..1], 20), (0, 0));
        assert_eq!(locked_days_in(&bars, 0), (0, 0));
        assert_eq!(locked_days_in(&bars, 20), (2, 1));
        assert_eq!(total_locked_days(&bars, 20), 3);
        // Trailing 2 sessions: 2026-03-12 (up) and 2026-03-13 (free).
        assert_eq!(locked_days_in(&bars, 2), (1, 0));
        assert_eq!(total_locked_days(&bars, 2), 1);
    }
}
