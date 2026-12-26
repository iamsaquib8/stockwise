//! The yearly return of money that was put in and taken out on different days (XIRR).

use chrono::NaiveDate;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::Serialize;
use std::collections::BTreeMap;

/// Money that moved on one day: negative when it was put in, positive when it came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CashFlow {
    pub day: NaiveDate,
    pub amount: Decimal,
}

/// The yearly rate at which all flows cancel out, or why there is none.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Yearly {
    /// 0.1 is 10% a year.
    Rate { rate: f64 },
    /// Money was in for less than a year. A yearly number would be a guess.
    TooShort { days: i64 },
    /// No rate fits, for example because nothing came back.
    NoRate,
    /// The money went in and out in a way that more than one rate fits.
    Several { rates: Vec<f64> },
}

/// Rates are looked for between a loss of 99.99% and a gain of 100,000% a year.
const LOWEST: f64 = 1e-4;
const HIGHEST: f64 = 1e3;
/// Between two looks. Two rates closer together than this (1% of `1 + rate`) can be missed.
const STEP: f64 = 0.01;

/// The yearly return of `flows`, in any order. The last one is what the rest is worth at the end. `days` says on how
/// many days money was in: ten days in one year and ten in another make no year.
///
/// The flows are exact; only the rate, which is a ratio, is a floating-point number. A year has 365
/// days, as in the XIRR function of spreadsheets.
#[must_use]
pub fn yearly(flows: &[CashFlow], days: i64) -> Yearly {
    let mut per_day: BTreeMap<NaiveDate, Decimal> = BTreeMap::new();
    for flow in flows {
        let sum = per_day.entry(flow.day).or_default();
        *sum = sum.saturating_add(flow.amount);
    }
    per_day.retain(|_, amount| !amount.is_zero());
    let Some((first, _)) = per_day.first_key_value() else {
        return Yearly::NoRate;
    };
    let both_ways = per_day.values().any(|a| a.is_sign_negative())
        && per_day.values().any(|a| a.is_sign_positive());
    if !both_ways {
        return Yearly::NoRate;
    }
    if days < 365 {
        return Yearly::TooShort { days };
    }
    let points: Vec<(f64, f64)> = per_day
        .iter()
        .filter_map(|(day, amount)| {
            let years = (*day - *first).num_days() as f64 / 365.0;
            Some((years, amount.to_f64()?))
        })
        .collect();
    let mut rates = zeros(|x| points.iter().map(|(t, a)| a * (-x * t).exp()).sum());
    match rates.len() {
        0 => Yearly::NoRate,
        1 => Yearly::Rate {
            rate: rates.remove(0),
        },
        _ => Yearly::Several { rates },
    }
}

/// Every rate `r` for which `value(ln(1 + r))` changes its sign, the lowest first.
fn zeros(value: impl Fn(f64) -> f64) -> Vec<f64> {
    let (low, high) = (LOWEST.ln(), HIGHEST.ln());
    let steps = ((high - low) / STEP).ceil() as usize;
    let mut found = Vec::new();
    let mut before = (low, value(low));
    for i in 1..=steps {
        let x = low + i as f64 * STEP;
        let here = (x, value(x));
        if here.1 == 0.0 {
            found.push(x);
        } else if before.1 != 0.0 && (before.1 < 0.0) != (here.1 < 0.0) {
            let (mut a, mut b) = (before.0, x);
            for _ in 0..80 {
                let middle = f64::midpoint(a, b);
                if (value(middle) < 0.0) == (before.1 < 0.0) {
                    a = middle;
                } else {
                    b = middle;
                }
            }
            found.push(f64::midpoint(a, b));
        }
        before = here;
    }
    found.into_iter().map(f64::exp_m1).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn day(text: &str) -> NaiveDate {
        text.parse().unwrap()
    }

    fn of(flows: &[(&str, Decimal)]) -> Yearly {
        let flows: Vec<_> = flows
            .iter()
            .map(|(d, amount)| CashFlow {
                day: day(d),
                amount: *amount,
            })
            .collect();
        let days = flows.iter().filter(|f| !f.amount.is_zero()).map(|f| f.day);
        let span = days.clone().max().zip(days.min());
        yearly(
            &flows,
            span.map_or(0, |(last, first)| (last - first).num_days()),
        )
    }

    fn rate(flows: &[(&str, Decimal)]) -> f64 {
        match of(flows) {
            Yearly::Rate { rate } => rate,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn one_year_is_the_plain_return() {
        let r = rate(&[("2025-01-01", dec!(-1000)), ("2026-01-01", dec!(1100))]);
        assert!((r - 0.1).abs() < 1e-9, "{r}");
        let lost = rate(&[("2025-01-01", dec!(-1000)), ("2026-01-01", dec!(1))]);
        assert!((lost + 0.999).abs() < 1e-9, "{lost}");
    }

    #[test]
    fn money_that_came_later_counts_for_less_time() {
        // The example in the documentation of the XIRR function of spreadsheets: 37.34%.
        let r = rate(&[
            ("2008-01-01", dec!(-10000)),
            ("2008-03-01", dec!(2750)),
            ("2008-10-30", dec!(4250)),
            ("2009-02-15", dec!(3250)),
            ("2009-04-01", dec!(2750)),
        ]);
        assert!((r - 0.373_362_535).abs() < 1e-6, "{r}");
    }

    #[test]
    fn the_order_of_the_flows_does_not_matter_and_one_day_is_one_flow() {
        let r = rate(&[
            ("2026-01-01", dec!(1200)),
            ("2025-01-01", dec!(-1500)),
            ("2025-01-01", dec!(500)),
        ]);
        assert!((r - 0.2).abs() < 1e-9, "{r}");
    }

    #[test]
    fn less_than_a_year_has_no_yearly_number() {
        assert_eq!(
            of(&[("2025-01-01", dec!(-1000)), ("2025-12-31", dec!(1500))]),
            Yearly::TooShort { days: 364 }
        );
        // A flow of nothing does not make the time longer.
        assert_eq!(
            of(&[
                ("2025-01-01", dec!(-1000)),
                ("2025-02-01", dec!(1500)),
                ("2026-06-01", dec!(0)),
            ]),
            Yearly::TooShort { days: 31 }
        );
    }

    #[test]
    fn only_the_days_on_which_money_was_in_count() {
        // Ten days, and ten days again three years later: 2% each time, and no 107% a year.
        let flows = [
            ("2022-01-01", dec!(-1000)),
            ("2022-01-11", dec!(1020)),
            ("2025-01-01", dec!(-1000)),
            ("2025-01-11", dec!(1020)),
        ];
        let flows = flows.map(|(d, amount)| CashFlow {
            day: day(d),
            amount,
        });
        assert_eq!(yearly(&flows, 20), Yearly::TooShort { days: 20 });
    }

    #[test]
    fn flows_in_one_direction_have_no_rate() {
        assert_eq!(
            of(&[("2024-01-01", dec!(-5)), ("2026-01-01", dec!(-5))]),
            Yearly::NoRate
        );
        assert_eq!(of(&[]), Yearly::NoRate);
        // In, out, in again, and no rate makes it zero.
        assert_eq!(
            of(&[
                ("2023-01-01", dec!(-1000)),
                ("2024-01-01", dec!(1000)),
                ("2025-01-01", dec!(-1000)),
            ]),
            Yearly::NoRate
        );
    }

    #[test]
    fn two_rates_that_both_fit_are_both_named() {
        // -100 (1+r)^2 + 230 (1+r) - 132 is zero at 10% and at 20%.
        let Yearly::Several { rates } = of(&[
            ("2021-01-01", dec!(-100)),
            ("2022-01-01", dec!(230)),
            ("2023-01-01", dec!(-132)),
        ]) else {
            panic!("one rate");
        };
        assert_eq!(rates.len(), 2, "{rates:?}");
        assert!((rates[0] - 0.1).abs() < 1e-9 && (rates[1] - 0.2).abs() < 1e-9);
    }

    #[test]
    fn a_change_of_direction_does_not_hide_the_only_rate() {
        let r = rate(&[
            ("2021-01-01", dec!(-1000)),
            ("2022-01-01", dec!(300)),
            ("2023-01-01", dec!(-100)),
            ("2024-01-01", dec!(1500)),
        ]);
        assert!(r > 0.1 && r < 0.3, "{r}");
    }
}
