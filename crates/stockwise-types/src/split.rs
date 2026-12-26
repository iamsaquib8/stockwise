//! Splits, bonus issues and reverse splits.

use crate::InstrumentId;
use rust_decimal::Decimal;
use std::fmt;

/// A company replaced its shares by more or fewer of them. A bonus issue does the same.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Split {
    /// The share.
    pub instrument: InstrumentId,
    /// Open of the first session that trades the new shares, in UTC nanoseconds.
    pub ex_ns: i64,
    /// `None` when the venue does not say it, or names something that is no split.
    pub ratio: Option<SplitRatio>,
}

/// How many new shares there are for how many old ones, without a common divisor: 10 for 1 after a
/// split into ten, 2 for 1 after a bonus issue of one for one, 1 for 8 after a reverse split.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitRatio {
    new: i64,
    old: i64,
}

/// A venue also lists spin-offs as splits, such as 1281 for 1000. Those change the price and leave the
/// number of shares alone. A stock dividend of 1% is 101 for 100.
///
/// It is the venue's own numbers that count: 1025 for 1000 was a spin-off, though 41 for 40 is the same.
const LARGEST_SMALLER_SIDE: i64 = 100;

impl SplitRatio {
    /// `None` for a ratio that is no split: 1 for 1, nothing for something, or one of a spin-off.
    #[must_use]
    pub fn try_new(new: Decimal, old: Decimal) -> Option<Self> {
        let scale = new.normalize().scale().max(old.normalize().scale());
        let factor = Decimal::from(10_i64.checked_pow(scale)?);
        let whole = |side: Decimal| i64::try_from(side.checked_mul(factor)?.normalize()).ok();
        let (new, old) = (whole(new)?, whole(old)?);
        if new <= 0 || old <= 0 || new == old || new.min(old) > LARGEST_SMALLER_SIDE {
            return None;
        }
        let (mut a, mut b) = (new, old);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        Some(Self {
            new: new / a,
            old: old / a,
        })
    }

    /// New shares for [`Self::old`] ones.
    #[must_use]
    pub const fn new_shares(self) -> i64 {
        self.new
    }

    /// Old shares that [`Self::new_shares`] replace.
    #[must_use]
    pub const fn old_shares(self) -> i64 {
        self.old
    }

    /// `qty` old shares in new ones, to 8 decimals.
    #[must_use]
    pub fn qty(self, qty: Decimal) -> Option<Decimal> {
        let new = qty.checked_mul(self.new.into())?;
        Some(new.checked_div(self.old.into())?.round_dp(8).normalize())
    }

    /// What one new share is worth when an old one is worth `price`.
    #[must_use]
    pub fn price(self, price: Decimal) -> Option<Decimal> {
        let old = price.checked_mul(self.old.into())?;
        Some(old.checked_div(self.new.into())?.normalize())
    }
}

impl fmt::Display for SplitRatio {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} for {}", self.new, self.old)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn a_ratio_is_kept_in_its_smallest_numbers_and_a_spin_off_is_none() {
        for (new, old, want) in [
            (dec!(10.0), dec!(1.0), Some("10 for 1")),
            (dec!(2), dec!(1), Some("2 for 1")),
            (dec!(1), dec!(8), Some("1 for 8")),
            (dec!(6), dec!(4), Some("3 for 2")),
            (dec!(1.05), dec!(1), Some("21 for 20")),
            (dec!(101), dec!(100), Some("101 for 100")),
            // General Electric, when it spun off its health and its energy business.
            (dec!(1281), dec!(1000), None),
            (dec!(1253), dec!(1000), None),
            // Becton Dickinson, when it spun off embecta: 41 for 40 would look like a stock dividend.
            (dec!(1025), dec!(1000), None),
            (dec!(1250), dec!(1000), None),
            (dec!(1.025), dec!(1), None),
            (dec!(1), dec!(1), None),
            (dec!(0), dec!(1), None),
            (dec!(-2), dec!(1), None),
            (dec!(2), dec!(0), None),
        ] {
            let ratio = SplitRatio::try_new(new, old).map(|r| r.to_string());
            assert_eq!(ratio.as_deref(), want, "{new}:{old}");
        }
    }

    #[test]
    fn quantity_and_price_move_against_each_other() {
        let ratio = |new, old| SplitRatio::try_new(new, old).unwrap();
        let split = ratio(dec!(10), dec!(1));
        assert_eq!(split.qty(dec!(5)), Some(dec!(50)));
        assert_eq!(split.price(dec!(1208.9)), Some(dec!(120.89)));
        let reverse = ratio(dec!(1), dec!(8));
        assert_eq!(reverse.qty(dec!(-20)), Some(dec!(-2.5)));
        assert_eq!(reverse.price(dec!(12.95)), Some(dec!(103.6)));
        assert_eq!(
            ratio(dec!(1), dec!(3)).qty(dec!(10)),
            Some(dec!(3.33333333))
        );
    }
}
