//! The unit a price feed quotes a listing in, and the only way from its numbers to money.
//!
//! London quotes most shares in pence, Johannesburg in cents and Tel Aviv in agorot. A [`Price`]
//! and a [`crate::Money`] are always in the main currency (pounds, rand, shekels); a number of the
//! feed becomes one only through [`QuoteUnit::to_main`]. [`Currency`] refuses the codes of those
//! smaller units, so `GBp` cannot be read as pounds by mistake.

use crate::error::TypesError;
use crate::money::{Currency, Price};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Code of the feed, main currency, how many of the unit make one of it, and its name.
type Unit = (&'static str, &'static str, u32, &'static str);

const SMALL: &[Unit] = &[
    ("GBp", "GBP", 100, "pence"),
    ("GBX", "GBP", 100, "pence"),
    ("ZAc", "ZAR", 100, "South African cents"),
    ("ILA", "ILS", 100, "Israeli agorot"),
];

macro_rules! main_units {
    ($($code:literal)*) => { &[$(($code, $code, 1, $code)),*] };
}

/// A code that is in neither list is refused: it could be another small unit, such as `KWF`.
const MAIN: &[Unit] = main_units!(
    "USD" "EUR" "GBP" "INR" "CHF" "SEK" "NOK" "DKK" "ISK" "PLN" "CZK" "HUF" "RON" "TRY" "SGD"
    "HKD" "CNY" "JPY" "KRW" "TWD" "THB" "MYR" "IDR" "PHP" "VND" "AUD" "NZD" "CAD" "BRL" "MXN"
    "CLP" "COP" "ARS" "ZAR" "ILS" "EGP" "SAR" "AED" "QAR"
);

/// What the numbers of a price feed are counted in.
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct QuoteUnit(&'static Unit);

impl QuoteUnit {
    /// The unit the feed calls `code`. Upper and lower case differ: `GBP` is pounds, `GBp` pence.
    pub fn from_feed(code: &str) -> Result<Self, TypesError> {
        SMALL
            .iter()
            .chain(MAIN)
            .find(|unit| unit.0 == code)
            .map(Self)
            .ok_or_else(|| TypesError::UnknownQuoteUnit(code.to_string()))
    }

    /// The code as the feed writes it.
    #[must_use]
    pub const fn code(self) -> &'static str {
        self.0.0
    }

    /// The currency that prices, cash and charges are booked in.
    #[must_use]
    pub fn currency(self) -> Currency {
        self.0
            .1
            .parse()
            .expect("the table holds main currencies only")
    }

    /// `pence` for `GBp`; `None` when the feed quotes in the main currency.
    #[must_use]
    pub const fn small_name(self) -> Option<&'static str> {
        if self.0.2 == 1 { None } else { Some(self.0.3) }
    }

    /// A number of the feed in the main currency: 250 pence are 2.50 pounds.
    #[must_use]
    pub fn to_main(self, quoted: Decimal) -> Option<Decimal> {
        quoted.checked_div(Decimal::from(self.0.2))
    }

    /// The reverse of [`Self::to_main`], for files that keep prices as the feed gave them.
    #[must_use]
    pub fn to_quoted(self, main: Decimal) -> Option<Decimal> {
        main.checked_mul(Decimal::from(self.0.2))
    }

    /// Whether `given` was most likely typed in the small unit: it is far above `market`, which is
    /// in the main currency. Always `false` for a listing that is quoted in its main currency.
    #[must_use]
    pub fn looks_small(self, given: Decimal, market: Price) -> bool {
        self.0.2 > 1
            && market
                .as_decimal()
                .checked_mul(Decimal::from(20))
                .is_some_and(|high| given >= high)
    }

    pub(crate) fn is_small(code: &str) -> bool {
        SMALL.iter().any(|unit| unit.0 == code)
    }
}

/// `GBp` and `GBX` are two names of one unit.
impl PartialEq for QuoteUnit {
    fn eq(&self, other: &Self) -> bool {
        (self.0.1, self.0.2) == (other.0.1, other.0.2)
    }
}

impl Eq for QuoteUnit {}

impl fmt::Debug for QuoteUnit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "QuoteUnit({})", self.code())
    }
}

/// `USD`, or `GBp (pence)`.
impl fmt::Display for QuoteUnit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.small_name() {
            Some(name) => write!(f, "{} ({name})", self.code()),
            None => f.write_str(self.code()),
        }
    }
}

impl TryFrom<String> for QuoteUnit {
    type Error = TypesError;

    fn try_from(code: String) -> Result<Self, Self::Error> {
        Self::from_feed(&code)
    }
}

impl From<QuoteUnit> for String {
    fn from(unit: QuoteUnit) -> Self {
        unit.code().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn unit(code: &str) -> QuoteUnit {
        QuoteUnit::from_feed(code).unwrap()
    }

    #[test]
    fn small_units_become_a_hundredth_of_the_main_currency_and_back() {
        for (code, main, quoted, want) in [
            ("GBp", "GBP", dec!(250), dec!(2.50)),
            ("GBX", "GBP", dec!(94.14), dec!(0.9414)),
            ("ZAc", "ZAR", dec!(73428), dec!(734.28)),
            ("ILA", "ILS", dec!(13650), dec!(136.50)),
            ("GBP", "GBP", dec!(137.35), dec!(137.35)),
            ("USD", "USD", dec!(792.88), dec!(792.88)),
            // As the feed sends a rounded float.
            (
                "GBp",
                "GBP",
                dec!(125.8499984741211),
                dec!(1.258499984741211),
            ),
        ] {
            let unit = unit(code);
            assert_eq!(unit.currency().code(), main);
            assert_eq!(unit.to_main(quoted), Some(want), "{code}");
            assert_eq!(unit.to_quoted(want), Some(quoted), "{code}");
            assert_eq!(serde_json::to_value(unit).unwrap(), code);
        }
        assert_eq!(unit("GBp"), unit("GBX"));
        assert_ne!(unit("GBp"), unit("GBP"));
        assert_eq!(unit("GBp").to_string(), "GBp (pence)");
    }

    #[test]
    fn every_main_unit_is_a_currency_and_no_small_one_is() {
        for (code, ..) in MAIN {
            assert_eq!(code.parse::<Currency>().unwrap().code(), *code);
            assert_eq!(unit(code).currency().code(), *code);
        }
        for (code, ..) in SMALL {
            assert!(code.parse::<Currency>().is_err(), "{code}");
        }
        // Upper case would hide what these are.
        assert!("ZAC".parse::<Currency>().is_err());
        assert!(Currency::try_new("GBp", 2).is_err());
        for scaled in ["GBX:2", "gbx:2", "ZAC:2", "ILA:0"] {
            assert!(scaled.parse::<Currency>().is_err(), "{scaled}");
        }
        assert_eq!("gbp".parse::<Currency>().unwrap(), Currency::GBP);
    }

    #[test]
    fn a_unit_that_is_not_known_is_refused() {
        for code in ["KWF", "USX", "gbp", "GBPp", "", "XXX"] {
            assert!(QuoteUnit::from_feed(code).is_err(), "{code}");
        }
    }

    #[test]
    fn a_price_typed_in_pence_is_noticed() {
        let market = Price::try_new(dec!(1.267)).unwrap();
        assert!(unit("GBp").looks_small(dec!(126), market));
        assert!(!unit("GBp").looks_small(dec!(1.5), market));
        assert!(!unit("GBP").looks_small(dec!(126), market));
    }
}
