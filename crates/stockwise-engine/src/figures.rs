//! What rules know of a company besides its prices, such as `dividend_yield`.
//!
//! Each figure counts from the day on which everybody could know it, so a test never uses one early. A figure that is
//! missing stays missing: a condition on it does not hold, and nothing is ranked by it.

use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use std::collections::BTreeMap;
use stockwise_types::{Dividend, InstrumentId};

/// A year, as `dividend_yield` counts it.
const YEAR_NS: i64 = 365 * 86_400 * 1_000_000_000;
/// Daily bars that cover such a year, with some to spare for holidays.
const YEAR_BARS: usize = 260;

/// What a rule can name, with the bars it needs from before. None of them takes arguments.
pub(crate) const NAMES: &[(&str, usize)] = &[("dividend_yield", YEAR_BARS)];

/// Whether rules can name `name` as a figure, and how many bars it needs.
pub(crate) fn bars_for(name: &str) -> Option<usize> {
    NAMES
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, bars)| *bars)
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
        sum.checked_div(Decimal::from_f64(close)?)?.to_f64()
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
