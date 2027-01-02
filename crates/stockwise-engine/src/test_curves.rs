//! The lines of a finished backtest, kept so that it can be looked at later: one small file for each test, beside the
//! log of tests. Without prices and without trades.

use crate::benchmark::{Assessment, index_name};
use crate::breakdown::{YearReturns, days_of, months};
use crate::calendar::is_long;
use crate::replay::ReplayResult;
use chrono::NaiveDate;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use stockwise_bus::hours::session_date;
use stockwise_types::{InstrumentId, MarketEvent};

/// The number in each file. One with a higher number is not read.
pub(crate) const FORMAT: u32 = 1;

/// About as many days as a chart can show.
const MAX_DAYS: usize = 200;

/// How one of the lines went.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestCurve {
    pub name: String,
    pub return_pct: f64,
    /// The largest fall below an earlier high, as the backtest printed it.
    pub fall_pct: f64,
    /// The return since the start, in percent, at the end of each of [`TestCurves::days`]. `None` on a day without a
    /// price.
    pub pct: Vec<Option<f64>>,
}

/// What is kept of a test besides its line in the log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestCurves {
    pub(crate) format: u32,
    /// Some days of the test, always with the last one and with those of the largest falls.
    pub days: Vec<NaiveDate>,
    pub strategy: TestCurve,
    /// Buying the same symbols at the start and keeping them. `None` when that could not buy any.
    pub holding: Option<TestCurve>,
    pub index: Option<TestCurve>,
    /// Return of each month. Empty for bars of several days.
    pub years: Vec<YearReturns>,
    /// Average share of the account in positions.
    pub invested_pct: f64,
    /// Why nothing was traded, when nothing was.
    pub no_trades: Option<String>,
    /// What the numbers do not show.
    pub notes: Vec<String>,
}

type Values = BTreeMap<NaiveDate, f64>;

/// The day of a value of the index at a time at which no bar of `events` ended. Its bars are as long as those, and
/// one of a day can be saved with an end on the next day.
fn index_day(symbol: &str, events: &[MarketEvent]) -> impl Fn(i64) -> Option<NaiveDate> + use<> {
    let bars = events.iter().filter_map(|event| match event {
        MarketEvent::Bar(bar) if is_long(bar) => Some(1),
        MarketEvent::Bar(bar) => Some(bar.close_ts_ns - bar.open_ts_ns),
        _ => None,
    });
    let length_ns = bars.min().unwrap_or(1);
    let id = symbol.parse::<InstrumentId>().ok();
    move |ts_ns| {
        let day = session_date(id.as_ref()?, ts_ns - length_ns);
        Some(day)
    }
}

/// The return since the start at the end of each day. `day` says it for a time that `days` does not have.
fn values(
    start: Decimal,
    days: &BTreeMap<i64, NaiveDate>,
    curve: &[(i64, Decimal)],
    day: impl Fn(i64) -> Option<NaiveDate>,
) -> Values {
    let pct = |value: Decimal| {
        let pct = (value.checked_div(start)? - Decimal::ONE).checked_mul(Decimal::ONE_HUNDRED)?;
        // A table shows two digits. More of them only make the file larger.
        pct.round_dp(4).to_f64()
    };
    let of = |ts_ns: &i64| days.get(ts_ns).copied().or_else(|| day(*ts_ns));
    curve
        .iter()
        .filter_map(|(ts_ns, value)| Some((of(ts_ns)?, pct(*value)?)))
        .collect()
}

/// The high before the largest fall, and its lowest day.
fn largest_fall(values: &Values) -> [Option<NaiveDate>; 2] {
    let (mut peak, mut high) = (0.0, None);
    let (mut worst, mut found) = (1.0, [None, None]);
    for (day, pct) in values {
        if *pct >= peak {
            (peak, high) = (*pct, Some(*day));
        }
        let left = (100.0 + pct) / (100.0 + peak);
        if left < worst {
            (worst, found) = (left, [high, Some(*day)]);
        }
    }
    found
}

impl TestCurves {
    /// The lines of a test on `events`. `notes` say what they do not show.
    #[must_use]
    pub fn new(
        result: &ReplayResult,
        assessment: &Assessment,
        events: &[MarketEvent],
        notes: Vec<String>,
    ) -> Self {
        let start = result.initial_cash.amount;
        let (by_time, _) = days_of(events);
        let held = &assessment.buy_and_hold;
        let bought = held.symbol.split(',').count() > held.not_bought.len();
        // Every value of these two is at the end of a bar of the test.
        let of = |curve| values(start, &by_time, curve, |_| None);
        let own = of(&result.equity_curve);
        let holding = bought.then(|| of(&held.equity_curve));
        let index = assessment.index.as_ref();
        let market = index.map(|index| {
            let day = index_day(&index.symbol, events);
            values(start, &by_time, &index.equity_curve, day)
        });

        let step = own.len().div_ceil(MAX_DAYS).max(1);
        let mut days: BTreeSet<NaiveDate> = own.keys().step_by(step).copied().collect();
        days.extend(own.keys().last());
        for line in [Some(&own), holding.as_ref(), market.as_ref()] {
            let fall = line.into_iter().flat_map(largest_fall).flatten();
            // The index can have a price on a day on which the symbols have none.
            days.extend(fall.filter(|day| own.contains_key(day)));
        }
        let line = |name: &str, return_pct, fall_pct, values: &Values| TestCurve {
            name: name.into(),
            return_pct,
            fall_pct,
            pct: days.iter().map(|day| values.get(day).copied()).collect(),
        };
        Self {
            format: FORMAT,
            strategy: line(
                &result.strategy,
                result.total_return_pct,
                result.max_drawdown_pct,
                &own,
            ),
            holding: holding.map(|values| {
                let (pct, fall) = (held.total_return_pct, held.max_drawdown_pct);
                line("Buy and hold", pct, fall, &values)
            }),
            index: index.zip(market).map(|(index, values)| {
                let (pct, fall) = (index.total_return_pct, index.max_drawdown_pct);
                line(index_name(&index.symbol), pct, fall, &values)
            }),
            years: months(result, events),
            invested_pct: assessment.exposure.avg_cash_used_pct,
            no_trades: assessment.no_trades_reason.clone(),
            notes,
            days: days.iter().copied().collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use stockwise_types::{Bar, Price};

    fn line(from: &str, values: &[f64]) -> Values {
        let first: NaiveDate = from.parse().unwrap();
        first.iter_days().zip(values.iter().copied()).collect()
    }

    #[test]
    fn the_largest_fall_goes_from_a_high_to_the_lowest_day_after_it() {
        let day = |d: u32| NaiveDate::from_ymd_opt(2026, 1, d);
        // 20 to 8 is 10% of 120, and 50 to 30 is 13.3% of 150.
        let values = line("2026-01-01", &[0.0, 20.0, 8.0, 50.0, 30.0, 40.0]);
        assert_eq!(largest_fall(&values), [day(4), day(5)]);
        // It can begin with the first price, which has no high before it.
        assert_eq!(
            largest_fall(&line("2026-01-01", &[-3.0, -9.0])),
            [None, day(2)]
        );
        assert_eq!(largest_fall(&line("2026-01-01", &[1.0, 2.0])), [None, None]);
        assert_eq!(largest_fall(&Values::new()), [None, None]);
    }

    #[test]
    fn a_day_has_the_value_of_its_last_bar() {
        let hour = 3_600 * 1_000_000_000;
        let first: NaiveDate = "2026-01-05".parse().unwrap();
        let days = BTreeMap::from([(10 * hour, first), (11 * hour, first)]);
        let curve = [(10 * hour, dec!(101)), (11 * hour, dec!(103))];
        let found = values(dec!(100), &days, &curve, |_| None);
        assert_eq!(found, Values::from([(first, 3.0)]));
        assert!(values(dec!(0), &days, &curve, |_| None).is_empty());
    }

    #[test]
    fn a_value_of_the_index_belongs_to_the_day_on_which_its_bar_opened() {
        let hour = 3_600 * 1_000_000_000;
        let bar = |symbol: &str, open: i64, hours: i64| {
            let price = Price::try_new(dec!(1)).unwrap();
            MarketEvent::Bar(Bar {
                instrument: symbol.parse().unwrap(),
                open_ts_ns: open,
                close_ts_ns: open + hours * hour,
                open: price,
                high: price,
                low: price,
                close: price,
                volume: dec!(1),
            })
        };
        // 2026-01-05 in New York and in Mumbai.
        let monday = 20_458 * 24 * hour;
        for (symbol, index, open, hours) in [
            ("AAPL", "^GSPC", monday + 14 * hour + hour / 2, 24),
            ("AAPL", "^GSPC", monday + 14 * hour + hour / 2, 6),
            ("TCS.NS", "^NSEI", monday + 4 * hour - hour / 4, 6),
        ] {
            let day = index_day(index, &[bar(symbol, open, hours)]);
            // Another end than that of the share.
            let found = day(open + hours * hour + 60);
            let want = NaiveDate::from_ymd_opt(2026, 1, 5);
            assert_eq!(found, want, "{symbol} {hours}");
        }
    }
}
