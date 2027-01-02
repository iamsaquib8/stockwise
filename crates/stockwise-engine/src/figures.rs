//! What rules know of a company besides its prices, such as `dividend_yield`.
//!
//! Each figure counts from the day on which everybody could know it, so a test never uses one early. A figure that is
//! missing stays missing: a condition on it does not hold, and nothing is ranked by it. A company that reports no more
//! has no figures after [`OLDEST_NS`].

use crate::calendar::BarSize;
use chrono::NaiveDate;
use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;
use stockwise_types::{Bar, Dividend, InstrumentId};

/// A year, as `dividend_yield` counts it.
const YEAR_NS: i64 = 365 * 86_400 * 1_000_000_000;
/// Daily bars covering a full 365-day calendar year for weekday shares, even with zero holidays
/// (262 intervals = 52 weeks + 2 weekdays = 366 calendar days).
const SHARE_YEAR_BARS: usize = 263;
/// Daily bars covering a full 365-day calendar year for 7-day crypto markets (365 intervals).
const COIN_YEAR_BARS: usize = 366;
/// Weekly bars covering a full 365-day calendar year (53 intervals = 371 calendar days).
const WEEK_YEAR_BARS: usize = 54;

/// How long a figure of a company counts without a newer one. Everybody reports at least once a year.
const OLDEST_NS: i64 = 400 * 86_400 * 1_000_000_000;

/// Figures a rule can name. None of them takes arguments.
pub(crate) const NAMES: &[&str] = &[
    "dividend_yield",
    "revenue_growth",
    "earnings_growth",
    "roe",
    "roce",
    "debt_to_equity",
    MARKET_CAP,
    EARNINGS_YIELD,
    BOOK_YIELD,
];
/// What the company is worth on the market, in the currency of the share.
pub(crate) const MARKET_CAP: &str = "market_cap";
const EARNINGS_YIELD: &str = "earnings_yield";
const BOOK_YIELD: &str = "book_yield";

/// Something that a source says of a company, and that the rules can use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Item {
    /// The last four quarters against the four before: 0.10 is 10% more.
    RevenueGrowth,
    EarningsGrowth,
    /// Net income of the last four quarters, as a part of the equity.
    Roe,
    /// Operating income of the last four quarters, as a part of capital employed (assets minus current liabilities).
    Roce,
    DebtToEquity,
    /// Amounts of the whole company.
    MarketCap,
    NetIncome,
    Equity,
    /// The number of shares, in the shares of today: as if every later split had been made already.
    Shares,
    /// Ratios to the price, from a source that gives no amounts.
    EarningsYield,
    BookYield,
}

impl Item {
    /// By the name that the rules use.
    #[must_use]
    pub fn named(name: &str) -> Option<Self> {
        Some(match name {
            "revenue_growth" => Self::RevenueGrowth,
            "earnings_growth" => Self::EarningsGrowth,
            "roe" => Self::Roe,
            "roce" => Self::Roce,
            "debt_to_equity" => Self::DebtToEquity,
            MARKET_CAP => Self::MarketCap,
            EARNINGS_YIELD => Self::EarningsYield,
            BOOK_YIELD => Self::BookYield,
            _ => return None,
        })
    }
}

/// Where a figure is from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    /// Such as `SEC EDGAR`.
    pub source: String,
    /// The end of the period that it is about.
    pub period_end: Option<NaiveDate>,
    /// The day on which everybody could know it.
    pub published: NaiveDate,
}

impl Origin {
    /// The first moment at which a rule may use it: the day after, because it can be published after the close.
    fn counts_from_ns(&self) -> i64 {
        // A day of long ago is before every moment that can be counted, and so too old.
        (i64::from(self.published.to_epoch_days()) + 1).saturating_mul(86_400 * 1_000_000_000)
    }
}

/// One figure as it was known from a day on.
#[derive(Debug, Clone, PartialEq)]
struct Dated {
    /// `None` when that day's report has it no more, or not in a form that can be used.
    value: Option<Decimal>,
    origin: Arc<Origin>,
}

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
    /// The opens of later days of which it is not known whether it paid, in order.
    unsure: Vec<i64>,
    /// Whether it can pay dividends. An index and a coin cannot.
    pays: bool,
    /// What is known of the company, the oldest first. `None` for a fund, which has no figures of its own.
    company: Option<BTreeMap<Item, Vec<Dated>>>,
    /// Why nothing is known of it, in words.
    unknown: Option<String>,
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
            ..Self::without_dividends()
        }
    }

    /// Name the days, by the opens of their bars, of which it is not known whether it paid. They only matter to the year
    /// after them.
    #[must_use]
    pub fn unsure_on(mut self, mut opens: Vec<i64>) -> Self {
        opens.sort_unstable();
        self.unsure = opens;
        self
    }

    /// A share or a fund whose dividends are not known.
    #[must_use]
    pub const fn without_dividends() -> Self {
        Self {
            dividends: None,
            unsure: Vec::new(),
            pays: true,
            company: Some(BTreeMap::new()),
            unknown: None,
        }
    }

    /// Say that it is a fund, which has no revenue, earnings or debt like a company.
    pub fn set_fund(&mut self) {
        self.company = None;
    }

    /// Say why nothing is known of the company.
    pub fn set_unknown(&mut self, why: impl Into<String>) {
        self.unknown = Some(why.into());
    }

    /// Add what `origin` says. They can come in any order. `None` ends an older value.
    pub fn add(&mut self, item: Item, value: Option<Decimal>, origin: &Arc<Origin>) {
        let Some(company) = &mut self.company else {
            return;
        };
        let known = company.entry(item).or_default();
        let at = known.partition_point(|one| one.origin.published <= origin.published);
        known.insert(
            at,
            Dated {
                value,
                origin: Arc::clone(origin),
            },
        );
    }

    /// What was known of `item` at `end_ns`, unless it is too old.
    fn item(&self, item: Item, end_ns: i64) -> Option<(Decimal, &Origin)> {
        let known = self.company.as_ref()?.get(&item)?;
        let counting = known.partition_point(|one| one.origin.counts_from_ns() <= end_ns);
        let one = known[..counting].last()?;
        let is_recent = end_ns.saturating_sub(one.origin.counts_from_ns()) <= OLDEST_NS;
        Some((one.value.filter(|_| is_recent)?, &one.origin))
    }

    /// The figure `name` at `end_ns`, where the share closed at `close`, and where it is from.
    fn figure(&self, name: &str, end_ns: i64, close: Decimal) -> Option<(Decimal, &Origin)> {
        // What a source gives as a ratio or an amount, it has worked out itself.
        if let Some(given) = self.item(Item::named(name)?, end_ns) {
            return Some(given);
        }
        let (shares, counted) = self.item(Item::Shares, end_ns)?;
        let size = shares.checked_mul(close)?;
        let part = |item| {
            let (amount, origin) = self.item(item, end_ns)?;
            Some((amount.checked_div(size)?, origin))
        };
        match name {
            MARKET_CAP => Some((size, counted)),
            EARNINGS_YIELD => part(Item::NetIncome),
            BOOK_YIELD => part(Item::Equity),
            _ => None,
        }
    }

    /// What went ex in the year that ended at `end_ns`, as a part of `close`.
    fn dividend_yield(&self, end_ns: i64, close: f64) -> Option<f64> {
        let (since_ns, paid) = self.dividends.as_ref()?;
        let from_ns = end_ns.checked_sub(YEAR_NS)?;
        let unsure = self.unsure.partition_point(|open_ns| *open_ns <= from_ns);
        if from_ns < *since_ns || self.unsure.get(unsure).is_some_and(|open| *open <= end_ns) {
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

    /// What is known of `id`, to add to it.
    pub fn get_mut(&mut self, id: &InstrumentId) -> Option<&mut ShareFigures> {
        self.0.get_mut(id)
    }

    /// Whether `id` can have the figure `name`, known or not.
    pub(crate) fn applies(&self, id: &InstrumentId, name: &str) -> bool {
        self.0.get(id).is_some_and(|share| {
            if name == "dividend_yield" {
                share.pays
            } else {
                share.company.is_some()
            }
        })
    }

    /// Why nothing is known of the company behind `id`.
    #[must_use]
    pub fn unknown(&self, id: &InstrumentId) -> Option<&str> {
        self.0.get(id)?.unknown.as_deref()
    }

    /// The figure `name` of the company behind `id` at the end of `bar`, and where it is from.
    #[must_use]
    pub fn sourced(&self, id: &InstrumentId, name: &str, bar: &Bar) -> Option<(f64, &Origin)> {
        let close = bar.close.as_decimal();
        let (value, origin) = self.0.get(id)?.figure(name, bar.close_ts_ns, close)?;
        Some((value.to_f64()?, origin))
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
            // Amounts stay exact up to here. The rules compare floats.
            _ => share
                .figure(name, end_ns, Decimal::from_f64(close)?)?
                .0
                .to_f64(),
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
    fn a_day_without_known_dividends_spoils_only_the_year_after_it() {
        let day = 86_400 * 1_000_000_000;
        let paid = [div(390 * day, dec!(0.5))];
        let figures = ShareFigures::with_dividends(0, &paid).unsure_on(vec![402 * day, 401 * day]);
        // A bar that opened on a day closes within it.
        let on = |n: i64| figures.dividend_yield(n * day + day / 2, 10.0);
        assert_eq!(on(400), Some(0.05));
        assert_eq!([on(401), on(402), on(500), on(766)], [None; 4]);
        assert_eq!(on(767), Some(0.0));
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

    #[test]
    fn a_figure_of_long_ago_is_too_old_and_not_a_figure_of_today() {
        let value = |published: &str| {
            let origin = Arc::new(Origin {
                source: "made up".into(),
                period_end: None,
                published: published.parse().unwrap(),
            });
            let mut known = ShareFigures::without_dividends();
            known.add(Item::Roe, Some(dec!(0.2)), &origin);
            let now: NaiveDate = "2026-03-06".parse().unwrap();
            let now_ns = i64::from(now.to_epoch_days()) * 86_400 * 1_000_000_000;
            known.figure("roe", now_ns, dec!(1)).map(|(value, _)| value)
        };
        assert_eq!(value("2026-02-01"), Some(dec!(0.2)));
        // These days do not fit into a time in nanoseconds.
        for day in ["1500-01-01", "0001-01-01"] {
            assert_eq!(value(day), None, "{day}");
        }
    }

    #[test]
    fn what_a_company_is_worth_is_exact() {
        let origin = Arc::new(Origin {
            source: "made up".into(),
            period_end: None,
            published: "2026-02-01".parse().unwrap(),
        });
        let mut known = ShareFigures::without_dividends();
        known.add(Item::Shares, Some(dec!(3)), &origin);
        known.add(Item::NetIncome, Some(dec!(0.03)), &origin);
        let mut figures = Figures::default();
        let id: InstrumentId = "AAPL".parse().unwrap();
        figures.insert(id.clone(), known);
        let now: NaiveDate = "2026-03-06".parse().unwrap();
        let now_ns = i64::from(now.to_epoch_days()) * 86_400 * 1_000_000_000;
        let value = |name| figures.value(&id, name, now_ns, 0.1);
        // Three times 0.1 is a little more than 0.3 in floats.
        assert_eq!(value("market_cap"), Some(0.3));
        assert_eq!(value("earnings_yield"), Some(0.1));
        assert_eq!(figures.value(&id, "earnings_yield", now_ns, 0.0), None);
    }
}
