//! What rules know of a company besides its prices, such as `dividend_yield`.
//!
//! Each figure counts from the day on which everybody could know it, so a test never uses one early. A figure that is
//! missing stays missing: a condition on it does not hold, and nothing is ranked by it.

use crate::calendar::BarSize;
use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use std::collections::BTreeMap;
use stockwise_types::{Dividend, InstrumentId};

/// A year, as `dividend_yield` counts it.
const YEAR_NS: i64 = 365 * 86_400 * 1_000_000_000;
/// Daily bars covering a full 365-day calendar year for weekday shares, even with zero holidays
/// (262 intervals = 52 weeks + 2 weekdays = 366 calendar days).
const SHARE_YEAR_BARS: usize = 263;
/// Daily bars covering a full 365-day calendar year for 7-day crypto markets (365 intervals).
const COIN_YEAR_BARS: usize = 366;
/// Weekly bars covering a full 365-day calendar year (53 intervals = 371 calendar days).
const WEEK_YEAR_BARS: usize = 54;

/// Figures a rule can name. None of them takes arguments.
pub(crate) const NAMES: &[&str] = &["dividend_yield"];

/// Whether rules can name `name` as a figure.
pub(crate) fn is_figure(name: &str) -> bool {
    NAMES.contains(&name)
}

/// How many bars of size `base` a rule on `symbols` needs before `name` has its first value.
pub(crate) fn bars_for(name: &str, base: BarSize, symbols: &[InstrumentId]) -> Option<usize> {
    if !is_figure(name) {
        return None;
    }
    match name {
        "dividend_yield" => {
            if base == BarSize::WEEK {
                return Some(WEEK_YEAR_BARS);
            }
            let days = if symbols.iter().any(InstrumentId::is_crypto_pair) {
                COIN_YEAR_BARS
            } else {
                SHARE_YEAR_BARS
            };
            let bars = if base.is_intraday() {
                days.saturating_mul(BarSize::DAY.bars_of(base, symbols))
            } else {
                days
            };
            Some(bars)
        }
        _ => Some(1),
    }
}

/// The figures of all symbols of a test or a screen.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Figures(BTreeMap<InstrumentId, ShareFigures>);

/// What is known of one symbol.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ShareFigures {
    /// Its dividends, the oldest first, and since when they are all known. `None` when they are not.
    dividends: Option<(i64, Vec<(i64, Decimal)>)>,
    /// Whether it can pay dividends. An index and a coin cannot.
    pays: bool,
}

impl ShareFigures {
    /// A share or a fund whose `dividends` are complete from `since_ns` on.
    #[must_use]
    pub fn with_dividends(since_ns: i64, dividends: &[Dividend]) -> Self {
        let paid = dividends.iter().map(|d| (d.ex_ns, d.amount));
        let mut paid: Vec<(i64, Decimal)> = paid.collect();
        paid.sort_by_key(|(ex_ns, _)| *ex_ns);
        Self {
            dividends: Some((since_ns, paid)),
            pays: true,
        }
    }

    /// A share or a fund whose dividends are not known.
    #[must_use]
    pub const fn without_dividends() -> Self {
        Self {
            dividends: None,
            pays: true,
        }
    }

    /// What went ex in the year that ended at `end_ns`, as a part of `close`.
    fn dividend_yield(&self, end_ns: i64, close: f64) -> Option<f64> {
        let (since_ns, paid) = self.dividends.as_ref()?;
        let from_ns = end_ns.checked_sub(YEAR_NS)?;
        if from_ns < *since_ns {
            return None;
        }
        let year = paid
            .iter()
            .filter(|(ex_ns, _)| (from_ns + 1..=end_ns).contains(ex_ns));
        let sum = year.fold(Decimal::ZERO, |sum, (_, amount)| {
            sum.saturating_add(*amount)
        });
        // In decimals up to here, so that a yield of exactly 3% is not above 0.03.
        let close = Decimal::from_f64(close).filter(|c| *c > Decimal::ZERO)?;
        sum.checked_div(close)?.to_f64()
    }
}

impl Figures {
    /// Say what is known of `id`. Without this, nothing applies to it.
    pub fn insert(&mut self, id: InstrumentId, figures: ShareFigures) {
        self.0.insert(id, figures);
    }

    /// Whether `id` can have the figure `name`, known or not.
    pub(crate) fn applies(&self, id: &InstrumentId, name: &str) -> bool {
        name != "dividend_yield" || self.0.get(id).is_some_and(|share| share.pays)
    }

    /// The figure `name` of `id` as it was known at the end of a bar that closed at `close`.
    pub(crate) fn value(
        &self,
        id: &InstrumentId,
        name: &str,
        end_ns: i64,
        close: f64,
    ) -> Option<f64> {
        let share = self.0.get(id)?;
        match name {
            "dividend_yield" => share.dividend_yield(end_ns, close),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn div(ex_ns: i64, amount: Decimal) -> Dividend {
        Dividend {
            instrument: "AAPL".parse().unwrap(),
            ex_ns,
            amount,
        }
    }

    #[test]
    fn yield_guards_non_positive_close_and_keeps_decimal_sum() {
        let day = 86_400 * 1_000_000_000;
        let end = 400 * day;
        let figures = ShareFigures::with_dividends(
            0,
            &[
                div(end - 10 * day, dec!(0.1)),
                div(end - 5 * day, dec!(0.2)),
            ],
        );
        assert_eq!(figures.dividend_yield(end, 10.0), Some(0.03));
        assert_eq!(figures.dividend_yield(end, 0.0), None);
        assert_eq!(figures.dividend_yield(end, -10.0), None);
        assert_eq!(figures.dividend_yield(end, f64::NAN), None);
        assert_eq!(figures.dividend_yield(end, f64::INFINITY), None);
    }

    #[test]
    fn dividend_yield_warmup_matches_bar_size_and_market() {
        let share: InstrumentId = "AAPL".parse().unwrap();
        let coin: InstrumentId = "BTC-USD".parse().unwrap();
        let hour = BarSize::parse("1h").unwrap();
        let one = std::slice::from_ref;
        assert_eq!(
            bars_for("dividend_yield", BarSize::DAY, one(&share)),
            Some(263)
        );
        assert_eq!(
            bars_for("dividend_yield", BarSize::DAY, one(&coin)),
            Some(366)
        );
        assert_eq!(
            bars_for("dividend_yield", BarSize::WEEK, one(&share)),
            Some(54)
        );
        assert_eq!(
            bars_for("dividend_yield", BarSize::WEEK, one(&coin)),
            Some(54)
        );
        let intraday = bars_for("dividend_yield", hour, one(&share)).unwrap();
        assert!(
            intraday > 263,
            "intraday warmup should scale with bar size: {intraday}"
        );
    }
}
