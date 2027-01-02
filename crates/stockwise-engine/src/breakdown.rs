//! Where the result of a backtest came from: which months, which shares, and how long the bad times lasted.

use crate::calendar::is_long;
use crate::dividends::{add, closed_results};
use crate::error::EngineError;
use crate::reason::{Reason, ReasonKind};
use crate::replay::ReplayResult;
use crate::short::FORCED_ID;
use crate::sim::FillTiming;
use chrono::{DateTime, Datelike, NaiveDate, Weekday};
use rust_decimal::prelude::{Signed, ToPrimitive};
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use stockwise_bus::hours::session_date;
use stockwise_types::{Bar, Fill, InstrumentId, MarketEvent, Position};

/// How many of the deepest falls are kept.
const FALLS: usize = 5;

/// The result of a backtest in parts.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Breakdown {
    /// One for each year, oldest first. Empty for bars of several days.
    pub years: Vec<YearReturns>,
    /// One for each share, in the order that was asked for.
    pub shares: Vec<ShareResult>,
    /// The deepest first, at most five.
    pub falls: Vec<Fall>,
    /// Every order that closed a position or a part of it, in the order in which they filled.
    pub sales: Vec<Sale>,
    /// What `sales` add up to for each reason.
    pub reasons: Vec<ReasonResult>,
}

/// An order that closed a position or a part of it, however many bars it took. For a short position it is the
/// purchase.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Sale {
    /// Of the order, as in the list of fills.
    pub client_order_id: String,
    pub instrument: InstrumentId,
    /// Of its last fill, in UTC nanoseconds, as in the list of fills.
    pub ts_ns: i64,
    pub qty: Decimal,
    /// After charges, with dividends.
    pub result: Decimal,
    /// `None` when the strategy does not say it.
    pub reason: Option<Reason>,
    /// The most that a unit was above its average purchase price at a close while the position was held, in percent
    /// of that price. Zero when it never was. For a short position, below the price at which it was sold.
    pub best_pct: Decimal,
    /// The most that it was below, zero or negative.
    pub worst_pct: Decimal,
}

/// What one kind of reason led to.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReasonResult {
    /// `None` when the strategy does not say it.
    pub kind: Option<ReasonKind>,
    pub sales: usize,
    /// Those with a result above zero.
    pub with_gain: usize,
    pub result: Decimal,
}

/// The return of each month of a year, in percent. The months multiply to the year.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct YearReturns {
    pub year: i32,
    pub return_pct: f64,
    pub months: Vec<MonthReturn>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MonthReturn {
    /// 1 to 12.
    pub month: u32,
    pub return_pct: f64,
    /// Whether the test covers every weekday of it.
    pub whole: bool,
}

/// What one share brought in a test. `closed` and `open` of all shares add up to the change of the account.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ShareResult {
    pub instrument: InstrumentId,
    /// Closing orders.
    pub trades: usize,
    /// Result of what was closed, after charges and with its dividends.
    pub closed: Decimal,
    /// Units held at the end, negative for a short position.
    pub open_qty: Decimal,
    /// Result of those at the last price, without the cost of selling them.
    pub open: Decimal,
    /// `closed` and `open` in percent of the starting cash. Those of all shares add up to the return of the test.
    pub return_pct: f64,
}

/// A time below the highest value so far.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Fall {
    /// The first day below the high.
    pub from: NaiveDate,
    /// The day of the lowest value.
    pub lowest: NaiveDate,
    /// The day on which the high was reached again. `None` when it was not.
    pub recovered: Option<NaiveDate>,
    /// How far below the high, in percent.
    pub depth_pct: f64,
    /// Calendar days from the first one to the recovery, or to the end of the test.
    pub days: i64,
}

fn pct(from: Decimal, to: Decimal) -> f64 {
    let change = to.checked_sub(from).and_then(|c| c.checked_div(from));
    let pct = change.and_then(|c| c.checked_mul(Decimal::ONE_HUNDRED));
    pct.and_then(|p| p.to_f64()).unwrap_or(0.0)
}

fn month_start(year: i32, month: u32) -> Option<NaiveDate> {
    NaiveDate::from_ymd_opt(year, month, 1)
}

fn is_weekday(day: &NaiveDate) -> bool {
    !matches!(day.weekday(), Weekday::Sat | Weekday::Sun)
}

/// Whether no weekday of the month of `day` lies before it, or after it.
fn begins_month(day: NaiveDate) -> bool {
    let start = month_start(day.year(), day.month());
    start.is_some_and(|start| {
        !start
            .iter_days()
            .take_while(|d| *d < day)
            .any(|d| is_weekday(&d))
    })
}

fn ends_month(day: NaiveDate) -> bool {
    let after = day.iter_days().skip(1);
    !after
        .take_while(|d| d.month() == day.month())
        .any(|d| is_weekday(&d))
}

/// `curve` has the value of the account at the end of each day or bar, `start` the one before the first.
fn years(start: Decimal, curve: &[(NaiveDate, Decimal)]) -> Vec<YearReturns> {
    let (Some((first, _)), Some((last, _))) = (curve.first(), curve.last()) else {
        return Vec::new();
    };
    let mut ends: BTreeMap<(i32, u32), Decimal> = BTreeMap::new();
    for (day, value) in curve {
        ends.insert((day.year(), day.month()), *value);
    }
    let whole = |of: (i32, u32)| {
        (of != (first.year(), first.month()) || begins_month(*first))
            && (of != (last.year(), last.month()) || ends_month(*last))
    };
    let mut years: Vec<(YearReturns, Decimal)> = Vec::new();
    let mut before = start;
    for (of, end) in ends {
        if years.last().is_none_or(|(y, _)| y.year != of.0) {
            let new = YearReturns {
                year: of.0,
                return_pct: 0.0,
                months: Vec::new(),
            };
            years.push((new, before));
        }
        let Some((year, began)) = years.last_mut() else {
            continue;
        };
        year.return_pct = pct(*began, end);
        year.months.push(MonthReturn {
            month: of.1,
            return_pct: pct(before, end),
            whole: whole(of),
        });
        before = end;
    }
    years.into_iter().map(|(year, _)| year).collect()
}

fn falls(start: Decimal, curve: &[(NaiveDate, Decimal)]) -> Vec<Fall> {
    let mut peak = start;
    let mut found: Vec<Fall> = Vec::new();
    // The lowest value of the fall that is going on.
    let mut low: Option<Decimal> = None;
    for (day, value) in curve {
        if *value >= peak {
            if low.take().is_some()
                && let Some(fall) = found.last_mut()
            {
                fall.recovered = Some(*day);
                fall.days = (*day - fall.from).num_days();
            }
            peak = *value;
            continue;
        }
        if low.is_none() {
            found.push(Fall {
                from: *day,
                lowest: *day,
                recovered: None,
                depth_pct: 0.0,
                days: 0,
            });
        }
        if let Some(fall) = found.last_mut() {
            if low.is_none_or(|low| *value < low) {
                low = Some(*value);
                (fall.lowest, fall.depth_pct) = (*day, -pct(peak, *value));
            }
            fall.days = (*day - fall.from).num_days();
        }
    }
    found.sort_by(|a, b| b.depth_pct.total_cmp(&a.depth_pct));
    found.truncate(FALLS);
    found
}

/// What each of `ids` brought. `last` has the last price of each.
fn shares(
    result: &ReplayResult,
    ids: &[InstrumentId],
    last: &BTreeMap<&InstrumentId, Decimal>,
) -> Result<Vec<ShareResult>, EngineError> {
    let overflow = || EngineError::Overflow("result of a share");
    let payments = result.payments();
    let start = result.initial_cash.amount;
    let closed = closed_results(&result.fills, &payments, result.initial_cash.currency)?;
    let mut all = Vec::with_capacity(ids.len());
    for id in ids {
        let mut share = ShareResult {
            instrument: id.clone(),
            trades: 0,
            closed: Decimal::ZERO,
            open_qty: Decimal::ZERO,
            open: Decimal::ZERO,
            return_pct: 0.0,
        };
        // All that the share took from the account and gave to it.
        let mut cash = Decimal::ZERO;
        let mut closing: BTreeSet<&str> = BTreeSet::new();
        let own = result.fills.iter().zip(&closed);
        for (fill, realized) in own.filter(|(fill, _)| fill.instrument == *id) {
            let signed = fill.side.sign();
            share.open_qty = add(share.open_qty, signed * fill.fill_qty.as_decimal())?;
            cash = add(cash, -signed * fill.notional(Decimal::ONE)?)?;
            cash = add(cash, -fill.fee.amount)?;
            if let Some(realized) = realized {
                share.closed = add(share.closed, *realized)?;
                closing.insert(&fill.venue_order_id);
            }
        }
        for paid in payments.iter().filter(|p| p.instrument == *id) {
            cash = add(cash, paid.cash)?;
        }
        let price = last.get(id).copied().unwrap_or_default();
        let held = share.open_qty.checked_mul(price).ok_or_else(overflow)?;
        let whole = add(cash, held)?;
        share.trades = closing.len();
        share.open = add(whole, -share.closed)?;
        share.return_pct = pct(start, add(start, whole)?);
        all.push(share);
    }
    Ok(all)
}

/// A position on its way, for [`Sale::best_pct`] and [`Sale::worst_pct`].
struct Way {
    position: Position,
    best: Decimal,
    worst: Decimal,
}

impl Way {
    fn fill(&mut self, fill: &Fill) -> Result<(), EngineError> {
        let before = self.position.net_qty();
        self.position.apply_fill(fill)?;
        let turned = before * self.position.net_qty() <= Decimal::ZERO;
        if turned {
            (self.best, self.worst) = (Decimal::ZERO, Decimal::ZERO);
        }
        Ok(())
    }

    fn close(&mut self, bar: &Bar) {
        let held = self.position.net_qty();
        let gone = self.position.avg_unit_cost().and_then(|cost| {
            let gain = bar.close.as_decimal().checked_sub(cost)? * held.signum();
            gain.checked_mul(Decimal::ONE_HUNDRED)?.checked_div(cost)
        });
        if let Some(gone) = gone {
            self.best = self.best.max(gone);
            self.worst = self.worst.min(gone);
        }
    }
}

/// How far each fill's position had gone when it filled: best and worst, by the place of the fill.
fn ways(result: &ReplayResult, bars: &[&Bar]) -> Result<Vec<(Decimal, Decimal)>, EngineError> {
    let mut out = vec![(Decimal::ZERO, Decimal::ZERO); result.fills.len()];
    let mut own: BTreeMap<&InstrumentId, Vec<&Bar>> = BTreeMap::new();
    for bar in bars {
        own.entry(&bar.instrument).or_default().push(*bar);
    }
    // A fill carries the end of its bar. At an open it comes before the close of that bar, and at a close after it.
    let after_close = result.fill_timing == FillTiming::SameClose;
    let currency = result.initial_cash.currency;
    for (id, mut bars) in own {
        bars.sort_by_key(|bar| bar.close_ts_ns);
        let mut way = Way {
            position: Position::new(id.clone(), currency, Decimal::ONE),
            best: Decimal::ZERO,
            worst: Decimal::ZERO,
        };
        let mut bars = bars.into_iter().peekable();
        let fills = result.fills.iter().enumerate();
        for (n, fill) in fills.filter(|(_, fill)| fill.instrument == *id) {
            let before = |bar: &&Bar| {
                bar.close_ts_ns < fill.ts_ns || (after_close && bar.close_ts_ns == fill.ts_ns)
            };
            while let Some(bar) = bars.next_if(before) {
                way.close(bar);
            }
            out[n] = (way.best, way.worst);
            way.fill(fill)?;
        }
    }
    Ok(out)
}

fn sales(result: &ReplayResult, bars: &[&Bar]) -> Result<Vec<Sale>, EngineError> {
    let closed = closed_results(
        &result.fills,
        &result.payments(),
        result.initial_cash.currency,
    )?;
    let ways = ways(result, bars)?;
    let mut place: BTreeMap<&str, usize> = BTreeMap::new();
    let mut sales: Vec<Sale> = Vec::new();
    for ((fill, realized), (best, worst)) in result.fills.iter().zip(closed).zip(ways) {
        let Some(realized) = realized else { continue };
        let n = *place.entry(&fill.venue_order_id).or_insert(sales.len());
        if n == sales.len() {
            let id = &fill.client_order_id;
            let forced = || {
                let forced = id.starts_with(FORCED_ID);
                forced.then(|| Reason::new(ReasonKind::Forced, ReasonKind::Forced.label()))
            };
            sales.push(Sale {
                client_order_id: id.clone(),
                instrument: fill.instrument.clone(),
                ts_ns: fill.ts_ns,
                qty: Decimal::ZERO,
                result: Decimal::ZERO,
                reason: result.reasons.get(id).cloned().or_else(forced),
                best_pct: Decimal::ZERO,
                worst_pct: Decimal::ZERO,
            });
        }
        let sale = &mut sales[n];
        sale.ts_ns = fill.ts_ns;
        sale.qty = add(sale.qty, fill.fill_qty.as_decimal())?;
        sale.result = add(sale.result, realized)?;
        let round =
            |pct: Decimal| pct.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero);
        (sale.best_pct, sale.worst_pct) = (round(best), round(worst));
    }
    Ok(sales)
}

fn by_reason(sales: &[Sale]) -> Result<Vec<ReasonResult>, EngineError> {
    let mut all: BTreeMap<Option<ReasonKind>, ReasonResult> = BTreeMap::new();
    for sale in sales {
        let kind = sale.reason.as_ref().map(|reason| reason.kind);
        let sum = all.entry(kind).or_insert(ReasonResult {
            kind,
            sales: 0,
            with_gain: 0,
            result: Decimal::ZERO,
        });
        sum.sales += 1;
        sum.with_gain += usize::from(sale.result > Decimal::ZERO);
        sum.result = add(sum.result, sale.result)?;
    }
    Ok(all.into_values().collect())
}

/// The day of each value of a test, by the time of the value, and whether the bars are of several days.
///
/// A saved daily bar can close on the next day, so a value belongs to the day on which its bar opened. That is the
/// day at the exchange: in Sydney a session opens on the evening before in UTC. A week belongs to the day on which it
/// closed.
pub(crate) fn days_of(events: &[MarketEvent]) -> (BTreeMap<i64, NaiveDate>, bool) {
    let mut days = BTreeMap::new();
    let mut long = false;
    for event in events {
        if let MarketEvent::Bar(bar) = event {
            let day_ns = if is_long(bar) {
                bar.close_ts_ns
            } else {
                bar.open_ts_ns
            };
            days.insert(bar.close_ts_ns, session_date(&bar.instrument, day_ns));
            long |= is_long(bar);
        }
    }
    (days, long)
}

/// `curve` by the day of each value, with that in UTC for a time that `days` does not have.
fn by_day(days: &BTreeMap<i64, NaiveDate>, curve: &[(i64, Decimal)]) -> Vec<(NaiveDate, Decimal)> {
    let day = |ts_ns: &i64| {
        let utc = || DateTime::from_timestamp_nanos(*ts_ns).date_naive();
        days.get(ts_ns).copied().unwrap_or_else(utc)
    };
    curve.iter().map(|(ts_ns, v)| (day(ts_ns), *v)).collect()
}

/// The return of each month of a test on `events`, as in [`Breakdown::years`].
pub(crate) fn months(result: &ReplayResult, events: &[MarketEvent]) -> Vec<YearReturns> {
    let (days, long) = days_of(events);
    if long {
        return Vec::new();
    }
    years(
        result.initial_cash.amount,
        &by_day(&days, &result.equity_curve),
    )
}

/// Take the `result` of a test of `ids` on `events` apart.
pub fn breakdown(
    result: &ReplayResult,
    ids: &[InstrumentId],
    events: &[MarketEvent],
) -> Result<Breakdown, EngineError> {
    let mut last: BTreeMap<&InstrumentId, Decimal> = BTreeMap::new();
    let mut bars = Vec::with_capacity(events.len());
    for event in events {
        if let MarketEvent::Bar(bar) = event {
            bars.push(bar);
            last.insert(&bar.instrument, bar.close.as_decimal());
        }
    }
    let (days, _) = days_of(events);
    let curve = by_day(&days, &result.equity_curve);
    let start = result.initial_cash.amount;
    let sales = sales(result, &bars)?;
    Ok(Breakdown {
        years: months(result, events),
        shares: shares(result, ids, &last)?,
        falls: falls(start, &curve),
        reasons: by_reason(&sales)?,
        sales,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn day(raw: &str) -> NaiveDate {
        raw.parse().unwrap()
    }

    fn curve(points: &[(&str, i64)]) -> Vec<(NaiveDate, Decimal)> {
        points.iter().map(|(d, v)| (day(d), (*v).into())).collect()
    }

    #[test]
    fn the_months_of_a_year_multiply_to_its_return() {
        let values = curve(&[
            // Friday 1 November 2024 is a whole month's first weekday.
            ("2024-11-01", 101),
            ("2024-11-29", 110),
            ("2024-12-31", 99),
            ("2025-01-02", 105),
            ("2025-01-31", 120),
            ("2025-03-14", 90),
        ]);
        let years = years(dec!(100), &values);
        let shape: Vec<(i32, Vec<(u32, bool)>)> = years
            .iter()
            .map(|y| {
                (
                    y.year,
                    y.months.iter().map(|m| (m.month, m.whole)).collect(),
                )
            })
            .collect();
        // No bar in February 2025, and March ends in its middle.
        let want = [
            (2024, vec![(11, true), (12, true)]),
            (2025, vec![(1, true), (3, false)]),
        ];
        assert_eq!(shape, want);
        let pcts: Vec<f64> = years[0].months.iter().map(|m| m.return_pct).collect();
        assert!((pcts[0] - 10.0).abs() < 1e-9 && (pcts[1] + 10.0).abs() < 1e-9);
        assert!((years[0].return_pct + 1.0).abs() < 1e-9);
        for year in &years {
            let growth = |m: &MonthReturn| 1.0 + m.return_pct / 100.0;
            let product: f64 = year.months.iter().map(growth).product();
            assert!((product - 1.0 - year.return_pct / 100.0).abs() < 1e-12);
        }
        let whole: f64 = years.iter().map(|y| 1.0 + y.return_pct / 100.0).product();
        assert!((whole - 0.9).abs() < 1e-12);
    }

    #[test]
    fn a_month_that_the_test_covers_in_part_is_marked() {
        let whole = |from: &str, to: &str| {
            let values = [(day(from), dec!(1)), (day(to), dec!(1))];
            let years = years(dec!(1), &values);
            years
                .iter()
                .flat_map(|y| &y.months)
                .map(|m| m.whole)
                .collect::<Vec<_>>()
        };
        // 1 August 2026 is a Saturday, 31 May 2026 a Sunday.
        assert_eq!(whole("2026-08-03", "2026-08-31"), [true]);
        assert_eq!(whole("2026-08-04", "2026-08-31"), [false]);
        assert_eq!(whole("2026-05-01", "2026-05-29"), [true]);
        assert_eq!(whole("2026-05-01", "2026-05-28"), [false]);
        assert_eq!(whole("2026-05-04", "2026-06-29"), [false, false]);
    }

    #[test]
    fn falls_are_from_the_first_day_below_the_high_to_the_day_it_is_back() {
        let values = curve(&[
            ("2026-01-01", 95),
            ("2026-01-02", 100),
            ("2026-01-05", 120),
            ("2026-01-06", 108),
            ("2026-01-07", 90),
            ("2026-01-08", 96),
            ("2026-01-12", 120),
            ("2026-01-13", 119),
            ("2026-01-14", 125),
            ("2026-01-15", 100),
            ("2026-01-20", 110),
        ]);
        let found = falls(dec!(100), &values);
        let shape: Vec<_> = (found.iter())
            .map(|f| {
                let back = f.recovered.map(|d| d.to_string());
                (f.from.to_string(), f.lowest.to_string(), back, f.days)
            })
            .collect();
        let of = |from: &str, low: &str, back: Option<&str>, days| {
            (
                from.to_string(),
                low.to_string(),
                back.map(String::from),
                days,
            )
        };
        assert_eq!(
            shape,
            [
                of("2026-01-06", "2026-01-07", Some("2026-01-12"), 6),
                of("2026-01-15", "2026-01-15", None, 5),
                // Below the starting cash from the first day.
                of("2026-01-01", "2026-01-01", Some("2026-01-02"), 1),
                of("2026-01-13", "2026-01-13", Some("2026-01-14"), 1),
            ]
        );
        assert!((found[0].depth_pct - 25.0).abs() < 1e-9);
        assert!((found[1].depth_pct - 20.0).abs() < 1e-9);
        assert!(falls(dec!(100), &curve(&[("2026-01-01", 100)])).is_empty());
    }

    #[test]
    fn only_the_five_deepest_falls_are_kept() {
        let mut points = Vec::new();
        for n in 0..8_i64 {
            let first = day("2026-01-01") + chrono::Days::new(2 * n as u64);
            points.push((first, Decimal::from(99 - n)));
            points.push((first.succ_opt().unwrap(), dec!(100)));
        }
        let found = falls(dec!(100), &points);
        let depths: Vec<f64> = found.iter().map(|f| f.depth_pct.round()).collect();
        assert_eq!(depths, [8.0, 7.0, 6.0, 5.0, 4.0]);
    }
}
