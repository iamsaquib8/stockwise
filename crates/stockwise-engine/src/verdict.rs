//! Ahead of the index, behind it, or too early to tell.

use serde::Serialize;

/// Months that a verdict needs.
pub const MONTHS_NEEDED: usize = 24;
/// How many standard errors the average month must be away from zero.
pub const SCORE_NEEDED: f64 = 2.5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Ahead,
    Behind,
    TooEarly,
}

/// A verdict and the reason for it in one sentence.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Judged {
    pub verdict: Verdict,
    pub why: String,
}

/// The average of `months`, and how many standard errors it is away from zero.
fn score(months: &[f64]) -> (f64, f64) {
    let n = months.len() as f64;
    let average = months.iter().sum::<f64>() / n;
    let spread = (months.iter().map(|m| (m - average).powi(2)).sum::<f64>() / (n - 1.0)).sqrt();
    // Without any spread the average is certain.
    let error = (spread / n.sqrt()).max(f64::MIN_POSITIVE);
    (average, average.abs() / error)
}

/// Judge the difference to the index in each whole month (0.01 is 1 point better than the index).
///
/// `money_ahead` says whether all of it together made more money than the index did. `unknown` is what is
/// missing from the numbers.
///
/// A verdict needs [`MONTHS_NEEDED`] months, an average month [`SCORE_NEEDED`] standard errors away from
/// zero, and money that points the same way. In 2,000 simulated accounts that were no better and no worse
/// than the index, about 9 in 100 got a verdict in ten years of monthly looks. With 12 months and a score
/// of 2 it would be 31 in 100.
#[must_use]
pub fn judge(months: &[f64], money_ahead: Option<bool>, unknown: Option<&str>) -> Judged {
    /// A smaller average is no difference worth a word: about 0.1% a year.
    const SMALLEST: f64 = 0.000_1;
    let too_early = |why: String| Judged {
        verdict: Verdict::TooEarly,
        why,
    };
    if let Some(unknown) = unknown {
        return too_early(format!("Not known: {unknown}."));
    }
    let Some(money_ahead) = money_ahead else {
        return too_early("There is no index to compare with.".into());
    };
    if months.len() < MONTHS_NEEDED {
        let s = if months.len() == 1 { "" } else { "s" };
        return too_early(format!(
            "{} whole month{s} so far, and a verdict needs {MONTHS_NEEDED}.",
            months.len()
        ));
    }
    let (average, score) = score(months);
    if average.abs() < SMALLEST {
        return too_early("It moved like the index.".into());
    }
    if score < SCORE_NEEDED {
        return too_early(format!(
            "The difference is within what chance explains (score {:.1}, needs {SCORE_NEEDED}).",
            (score * 10.0).floor() / 10.0
        ));
    }
    if (average > 0.0) != money_ahead {
        return too_early("The average month and the money point in different directions.".into());
    }
    Judged {
        verdict: if money_ahead {
            Verdict::Ahead
        } else {
            Verdict::Behind
        },
        why: format!(
            "Over {} months the difference is larger than chance usually explains.",
            months.len()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `n` months around `average`, each `swing` above or below it.
    fn months(n: usize, average: f64, swing: f64) -> Vec<f64> {
        (0..n)
            .map(|i| average + if i % 2 == 0 { swing } else { -swing })
            .collect()
    }

    fn of(months: &[f64], ahead: bool) -> Verdict {
        judge(months, Some(ahead), None).verdict
    }

    #[test]
    fn a_clear_difference_over_two_years_is_a_verdict() {
        assert_eq!(of(&months(24, 0.02, 0.03), true), Verdict::Ahead);
        assert_eq!(of(&months(24, -0.02, 0.03), false), Verdict::Behind);
    }

    #[test]
    fn before_two_years_it_is_too_early_however_large_the_difference() {
        let judged = judge(&months(23, 0.2, 0.01), Some(true), None);
        assert_eq!(judged.verdict, Verdict::TooEarly);
        assert_eq!(
            judged.why,
            "23 whole months so far, and a verdict needs 24."
        );
        let one = judge(&[0.2], Some(true), None);
        assert_eq!(one.why, "1 whole month so far, and a verdict needs 24.");
    }

    #[test]
    fn a_difference_that_the_usual_ups_and_downs_explain_is_no_verdict() {
        // The average is 0.5% a month and one month in two is 5% off: a score of about 0.5.
        let judged = judge(&months(24, 0.005, 0.05), Some(true), None);
        assert_eq!(judged.verdict, Verdict::TooEarly);
        assert!(judged.why.contains("chance"), "{}", judged.why);
        // The same average is enough once the months are calm.
        assert_eq!(of(&months(24, 0.005, 0.005), true), Verdict::Ahead);
    }

    #[test]
    fn the_money_has_to_point_the_same_way_as_the_months() {
        assert_eq!(of(&months(24, 0.02, 0.03), false), Verdict::TooEarly);
        assert_eq!(
            judge(&months(24, 0.02, 0.03), None, None).verdict,
            Verdict::TooEarly
        );
    }

    #[test]
    fn a_holding_that_moves_with_the_index_is_no_verdict() {
        assert_eq!(of(&[0.0; 30], true), Verdict::TooEarly);
        // 0.001% a month, every month.
        assert_eq!(of(&[0.000_01; 30], true), Verdict::TooEarly);
        // Losing 0.2% every single month is a verdict, although nothing varies.
        assert_eq!(of(&[-0.002; 30], false), Verdict::Behind);
    }

    #[test]
    fn what_is_not_known_comes_before_every_number() {
        let judged = judge(
            &months(60, 0.05, 0.01),
            Some(true),
            Some("the price of X is missing"),
        );
        assert_eq!(judged.verdict, Verdict::TooEarly);
        assert_eq!(judged.why, "Not known: the price of X is missing.");
    }

    /// The numbers in the text of [`judge`] and in `docs/returns.md`.
    #[test]
    fn accounts_no_better_than_the_index_seldom_get_a_verdict() {
        const ACCOUNTS: usize = 2_000;
        // The sum of twelve even numbers is close to a bell curve.
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        let mut month = || {
            let sum: f64 = (0..12)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    (state >> 11) as f64 / (1_u64 << 53) as f64
                })
                .sum();
            // 10% a year away from the index, up or down.
            (sum - 6.0) * 0.1 / 12_f64.sqrt()
        };
        let (mut strict, mut loose) = (0, 0);
        for _ in 0..ACCOUNTS {
            let months: Vec<f64> = (0..120).map(|_| month()).collect();
            let looks = || (1..=months.len()).map(|n| &months[..n]);
            let ahead = |m: &[f64]| Some(m.iter().sum::<f64>() > 0.0);
            let judged = |m: &[f64]| judge(m, ahead(m), None).verdict != Verdict::TooEarly;
            strict += usize::from(looks().any(judged));
            loose += usize::from(looks().skip(11).any(|m| score(m).1 >= 2.0));
        }
        let share = |n: usize| n as f64 / ACCOUNTS as f64;
        assert!((0.07..0.12).contains(&share(strict)), "{}", share(strict));
        assert!((0.28..0.34).contains(&share(loose)), "{}", share(loose));
    }
}
