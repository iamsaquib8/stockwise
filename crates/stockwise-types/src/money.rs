//! Exact `Decimal` and minor-unit financial primitives (`Currency`, `Money`, `Price`, `Qty`, `Side`).

use crate::error::TypesError;
use crate::quote_unit::QuoteUnit;
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::str::FromStr;

/// Fixed-size stack-allocated currency descriptor storing up to 8 uppercase ASCII
/// code bytes (NUL-padded) and the minor-unit decimal scale (`u8`).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Currency([u8; 8], u8);

impl Currency {
    /// United States Dollar (`scale = 2`, cents).
    pub const USD: Self = Self(*b"USD\0\0\0\0\0", 2);
    /// Indian Rupee (`scale = 2`, paise).
    pub const INR: Self = Self(*b"INR\0\0\0\0\0", 2);
    /// Tether USD quote asset (`scale = 8`, crypto quote precision).
    pub const USDT: Self = Self(*b"USDT\0\0\0\0", 8);
    /// Euro (`scale = 2`, euro cents).
    pub const EUR: Self = Self(*b"EUR\0\0\0\0\0", 2);
    /// British Pound Sterling (`scale = 2`, pence).
    pub const GBP: Self = Self(*b"GBP\0\0\0\0\0", 2);
    /// Bitcoin (`scale = 8`, satoshis).
    pub const BTC: Self = Self(*b"BTC\0\0\0\0\0", 8);
    /// USD Coin quote asset (`scale = 8`, crypto quote precision).
    pub const USDC: Self = Self(*b"USDC\0\0\0\0", 8);

    /// Construct a `Currency` from a 1..=8 ASCII alphanumeric ticker and minor scale (`<= 28`).
    pub fn try_new(code: &str, minor_scale: u8) -> Result<Self, TypesError> {
        let trimmed = code.trim();
        if trimmed.is_empty()
            || trimmed.len() > 8
            || minor_scale > 28
            // Upper case would turn pence into pounds.
            || (trimmed.ends_with(|c: char| c.is_ascii_lowercase()) && QuoteUnit::is_small(trimmed))
            || !trimmed.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return Err(TypesError::InvalidCurrency(format!("{code}:{minor_scale}")));
        }
        let mut buf = [0_u8; 8];
        for (dst, src) in buf.iter_mut().zip(trimmed.bytes()) {
            *dst = src.to_ascii_uppercase();
        }
        Ok(Self(buf, minor_scale))
    }

    /// Canonical uppercase ASCII currency code (e.g. `"USD"`, `"INR"`, `"USDT"`).
    pub fn code(&self) -> &str {
        let len = self.0.iter().position(|&b| b == 0).unwrap_or(self.0.len());
        std::str::from_utf8(&self.0[..len]).unwrap_or("INVALID")
    }

    /// Number of decimal digits in one major unit (`2` for USD/INR, `8` for BTC/crypto quote scales).
    pub const fn minor_scale(&self) -> u32 {
        self.1 as u32
    }

    fn default_minor_scale(upper_code: &str) -> u8 {
        match upper_code {
            // Standard crypto quote & base scales
            "USDT" | "BTC" | "USDC" | "ETH" | "SOL" | "BNB" | "FDUSD" => 8,
            // ISO-4217 zero-decimal currencies
            "BIF" | "CLP" | "DJF" | "GNF" | "ISK" | "JPY" | "KMF" | "KRW" | "PYG" | "RWF"
            | "UGX" | "VND" | "VUV" | "XAF" | "XOF" | "XPF" => 0,
            // ISO-4217 three-decimal currencies
            "BHD" | "IQD" | "JOD" | "KWD" | "LYD" | "OMR" | "TND" => 3,
            // ISO-4217 four-decimal currencies
            "CLF" | "UYW" => 4,
            // Default ISO-4217 2-decimal minor unit (USD, INR, EUR, GBP, etc.)
            _ => 2,
        }
    }
}

impl fmt::Debug for Currency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Currency({}, scale={})", self.code(), self.minor_scale())
    }
}

impl fmt::Display for Currency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl FromStr for Currency {
    type Err = TypesError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err(TypesError::InvalidCurrency(s.to_string()));
        }
        // Hundredths of a currency are no currency, see `QuoteUnit`.
        let code = trimmed.split(':').next().unwrap_or(trimmed);
        if QuoteUnit::is_small(code)
            || matches!(code.to_ascii_uppercase().as_str(), "GBX" | "ZAC" | "ILA")
        {
            return Err(TypesError::InvalidCurrency(s.to_string()));
        }
        if let Some((code_part, scale_part)) = trimmed.split_once(':') {
            if code_part.is_empty()
                || scale_part.is_empty()
                || !code_part.bytes().all(|b| b.is_ascii_alphanumeric())
                || !scale_part.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(TypesError::InvalidCurrency(s.to_string()));
            }
            let scale: u8 = scale_part
                .parse()
                .map_err(|_| TypesError::InvalidCurrency(s.to_string()))?;
            Self::try_new(code_part, scale).map_err(|_| TypesError::InvalidCurrency(s.to_string()))
        } else {
            let upper = trimmed.to_ascii_uppercase();
            let scale = Self::default_minor_scale(&upper);
            Self::try_new(&upper, scale).map_err(|_| TypesError::InvalidCurrency(s.to_string()))
        }
    }
}

impl TryFrom<String> for Currency {
    type Error = TypesError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl TryFrom<&str> for Currency {
    type Error = TypesError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl Serialize for Currency {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let code = self.code();
        if self.1 == Self::default_minor_scale(code) {
            serializer.serialize_str(code)
        } else {
            serializer.collect_str(&format_args!("{code}:{}", self.1))
        }
    }
}

impl<'de> Deserialize<'de> for Currency {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        raw.parse::<Self>().map_err(serde::de::Error::custom)
    }
}

/// Currency-tagged exact `Decimal` monetary value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Money {
    /// Exact major-unit monetary amount.
    pub amount: Decimal,
    /// Denomination currency and minor-unit scale.
    pub currency: Currency,
}

impl Money {
    /// Construct a `Money` value from an exact `Decimal` amount and `Currency`.
    pub const fn new(amount: Decimal, currency: Currency) -> Self {
        Self { amount, currency }
    }

    /// Construct a zero `Money` value in `currency`.
    pub const fn zero(currency: Currency) -> Self {
        Self {
            amount: Decimal::ZERO,
            currency,
        }
    }

    /// Returns `true` when `amount` is zero.
    pub fn is_zero(&self) -> bool {
        self.amount.is_zero()
    }

    /// Currency-checked exact addition.
    pub fn checked_add(self, rhs: Self) -> Result<Self, TypesError> {
        if self.currency != rhs.currency {
            return Err(TypesError::CurrencyMismatch {
                expected: self.currency,
                actual: rhs.currency,
            });
        }
        let amount = self
            .amount
            .checked_add(rhs.amount)
            .ok_or(TypesError::ArithmeticOverflow)?;
        Ok(Self {
            amount,
            currency: self.currency,
        })
    }

    /// Currency-checked exact subtraction.
    pub fn checked_sub(self, rhs: Self) -> Result<Self, TypesError> {
        if self.currency != rhs.currency {
            return Err(TypesError::CurrencyMismatch {
                expected: self.currency,
                actual: rhs.currency,
            });
        }
        let amount = self
            .amount
            .checked_sub(rhs.amount)
            .ok_or(TypesError::ArithmeticOverflow)?;
        Ok(Self {
            amount,
            currency: self.currency,
        })
    }

    /// Fallible conversion to signed integer minor units (`i64`) at `self.currency.minor_scale()`,
    /// rounding sub-minor fractions via banker's rounding (`MidpointNearestEven`).
    /// Returns [`TypesError::ArithmeticOverflow`] when rescaling overflows or the result exceeds
    /// `i64::MIN..=i64::MAX`.
    pub fn try_to_minor_i64(&self) -> Result<i64, TypesError> {
        let target_scale = self.currency.minor_scale();
        let mut rounded = self.amount.round_dp(target_scale);
        rounded.rescale(target_scale);
        if rounded.scale() != target_scale {
            return Err(TypesError::ArithmeticOverflow);
        }
        i64::try_from(rounded.mantissa()).map_err(|_| TypesError::ArithmeticOverflow)
    }

    /// Convert to signed integer minor units (`i64`) at `self.currency.minor_scale()`,
    /// rounding sub-minor fractions via banker's rounding (`MidpointNearestEven`).
    /// Saturates to `i64::MIN` / `i64::MAX` on overflow; prefer [`Self::try_to_minor_i64`].
    pub fn to_minor_i64(&self) -> i64 {
        let target_scale = self.currency.minor_scale();
        let mut rounded = self.amount.round_dp(target_scale);
        rounded.rescale(target_scale);
        let mantissa = if rounded.scale() < target_scale {
            if rounded.is_sign_negative() {
                i128::from(i64::MIN)
            } else {
                i128::from(i64::MAX)
            }
        } else {
            rounded.mantissa()
        };
        mantissa.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
    }

    /// Reconstruct an exact `Money` value from integer minor units (`i64`) and `Currency`.
    pub fn from_minor_i64(minor: i64, currency: Currency) -> Self {
        Self {
            amount: Decimal::new(minor, currency.minor_scale()),
            currency,
        }
    }

    /// Apportion `total_minor` across `weights` using largest-remainder integer distribution
    /// (`|total_minor| * w_i / sum_w`), assigning 1 minor unit at a time by descending
    /// `(remainder, -index)` tie-break and re-applying sign so `sum(parts) == total_minor`.
    pub fn apportion_minor(total_minor: i64, weights: &[u64]) -> Result<Vec<i64>, TypesError> {
        if weights.is_empty() {
            return Err(TypesError::InvalidAllocationWeights);
        }
        let sum_w = weights
            .iter()
            .try_fold(0_u128, |acc, &w| acc.checked_add(u128::from(w)))
            .ok_or(TypesError::InvalidAllocationWeights)?;
        if sum_w == 0 {
            return Err(TypesError::InvalidAllocationWeights);
        }
        if total_minor == 0 {
            return Ok(vec![0; weights.len()]);
        }

        let is_negative = total_minor < 0;
        let abs_total = u128::from(total_minor.unsigned_abs());

        let mut quotas = Vec::with_capacity(weights.len());
        let mut remainders = Vec::with_capacity(weights.len());
        let mut allocated: u128 = 0;

        for &w in weights {
            let numer = abs_total * u128::from(w);
            let q = numer / sum_w;
            let r = numer % sum_w;
            quotas.push(q as u64);
            remainders.push(r);
            allocated += q;
        }

        let leftover = (abs_total - allocated) as usize;
        if leftover > 0 {
            let mut order: Vec<usize> = (0..weights.len()).collect();
            order.sort_by(|&a, &b| remainders[b].cmp(&remainders[a]).then_with(|| a.cmp(&b)));
            for &idx in order.iter().take(leftover) {
                quotas[idx] += 1;
            }
        }

        let signed = quotas
            .into_iter()
            .map(|q| {
                if is_negative {
                    if q == i64::MIN.unsigned_abs() {
                        i64::MIN
                    } else {
                        -(q as i64)
                    }
                } else {
                    q as i64
                }
            })
            .collect();

        Ok(signed)
    }
}

/// What each currency of a new paper account, and a backtest, begins with.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StartingCash(Vec<Money>);

impl StartingCash {
    /// For each currency the user chose no amount for.
    pub const DEFAULT: Decimal = Decimal::from_parts(100_000, 0, 0, false, 0);

    /// Take an amount the user chose. `Err` says what is wrong with it.
    pub fn choose(&mut self, money: Money) -> Result<(), String> {
        let code = money.currency.code();
        if money.amount <= Decimal::ZERO {
            return Err(format!("{} (must be more than zero)", money.amount));
        }
        if self.chosen(money.currency).is_some() {
            return Err(format!("{} ({code} is there twice)", money.amount));
        }
        self.0.push(money);
        Ok(())
    }

    /// These amounts, and those of `others` for every currency that has none here.
    #[must_use]
    pub fn before(&self, others: &Self) -> Self {
        let mut all = self.0.clone();
        let missing = |m: &&Money| self.chosen(m.currency).is_none();
        all.extend(others.0.iter().filter(missing).copied());
        Self(all)
    }

    /// The amount the user chose for `currency`, if any.
    #[must_use]
    pub fn chosen(&self, currency: Currency) -> Option<Money> {
        let own = |m: &&Money| m.currency.code() == currency.code();
        let chosen = self.0.iter().find(own)?;
        Some(Money::new(chosen.amount, currency))
    }

    /// What `currency` begins with.
    #[must_use]
    pub fn of(&self, currency: Currency) -> Money {
        self.chosen(currency)
            .unwrap_or(Money::new(Self::DEFAULT, currency))
    }
}

impl fmt::Display for Money {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.amount, self.currency)
    }
}

/// Strictly positive (`> 0`) exact `Decimal` market/order price.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "Decimal", into = "Decimal")]
pub struct Price(Decimal);

impl Price {
    /// Construct a validated `Price`, rejecting `<= 0` values.
    pub fn try_new(value: Decimal) -> Result<Self, TypesError> {
        if value <= Decimal::ZERO {
            return Err(TypesError::NonPositivePrice(value));
        }
        Ok(Self(value))
    }

    /// Construct a validated `Price` from an integer mantissa and decimal scale.
    pub fn from_mantissa(mantissa: i64, scale: u32) -> Result<Self, TypesError> {
        let value = Decimal::try_from_i128_with_scale(i128::from(mantissa), scale)
            .map_err(|_| TypesError::ArithmeticOverflow)?;
        Self::try_new(value)
    }

    /// Return the underlying exact `Decimal`.
    pub const fn as_decimal(&self) -> Decimal {
        self.0
    }
}

impl TryFrom<Decimal> for Price {
    type Error = TypesError;

    fn try_from(value: Decimal) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<Price> for Decimal {
    fn from(price: Price) -> Self {
        price.0
    }
}

impl fmt::Display for Price {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

/// Signed exact `Decimal` quantity (`> 0` long, `< 0` short, `0` flat).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Qty(Decimal);

impl Qty {
    /// Zero quantity constant.
    pub const ZERO: Self = Self(Decimal::ZERO);

    /// Wrap an exact `Decimal` quantity.
    pub const fn new(value: Decimal) -> Self {
        Self(value)
    }

    /// Return the underlying exact `Decimal`.
    pub const fn as_decimal(&self) -> Decimal {
        self.0
    }

    /// Returns `true` when quantity is exactly zero.
    pub fn is_zero(&self) -> bool {
        self.0.is_zero()
    }

    /// Returns `true` when quantity is strictly positive (`> 0`).
    pub fn is_long(&self) -> bool {
        self.0 > Decimal::ZERO
    }

    /// Returns `true` when quantity is strictly negative (`< 0`).
    pub fn is_short(&self) -> bool {
        self.0 < Decimal::ZERO
    }

    /// Return the absolute magnitude (`|q|`) as a non-negative `Qty`.
    pub fn abs(&self) -> Self {
        Self(self.0.abs())
    }
}

impl From<Decimal> for Qty {
    fn from(value: Decimal) -> Self {
        Self(value)
    }
}

impl From<Qty> for Decimal {
    fn from(qty: Qty) -> Self {
        qty.0
    }
}

impl fmt::Display for Qty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

/// Trade or order execution direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Side {
    /// Buy / long-increasing direction (`+1`).
    Buy,
    /// Sell / short-increasing direction (`-1`).
    Sell,
}

impl Side {
    /// Signed unit multiplier (`+1` for `Side::Buy`, `-1` for `Side::Sell`).
    pub fn sign(self) -> Decimal {
        match self {
            Self::Buy => Decimal::ONE,
            Self::Sell => Decimal::NEGATIVE_ONE,
        }
    }

    /// Return the opposite side.
    pub const fn opposite(self) -> Self {
        match self {
            Self::Buy => Self::Sell,
            Self::Sell => Self::Buy,
        }
    }
}

impl fmt::Display for Side {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Buy => f.write_str("BUY"),
            Self::Sell => f.write_str("SELL"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::TypesError;
    use rust_decimal_macros::dec;

    #[test]
    fn apportion_minor_conserves_exact_total_across_partial_fills() {
        let parts = Money::apportion_minor(100, &[1, 1, 1]).unwrap();
        assert_eq!(parts, vec![34, 33, 33]);
        assert_eq!(parts.iter().sum::<i64>(), 100);

        let neg = Money::apportion_minor(-100, &[1, 1, 1]).unwrap();
        assert_eq!(neg, vec![-34, -33, -33]);
        assert_eq!(neg.iter().sum::<i64>(), -100);
    }

    #[test]
    fn apportion_minor_handles_weighted_zero_and_extreme_bounds() {
        // Weighted largest-remainder with deterministic index tie-breaking
        let weighted = Money::apportion_minor(10, &[1, 2, 1]).unwrap();
        // 10 * 1 / 4 = 2 r 2, 10 * 2 / 4 = 5 r 0, 10 * 1 / 4 = 2 r 2 -> +1 goes to index 0
        assert_eq!(weighted, vec![3, 5, 2]);
        assert_eq!(weighted.iter().sum::<i64>(), 10);

        // Zero-weight buckets never receive remainder pennies
        let with_zero = Money::apportion_minor(100, &[0, 1, 1, 1]).unwrap();
        assert_eq!(with_zero, vec![0, 34, 33, 33]);
        assert_eq!(with_zero.iter().sum::<i64>(), 100);

        // Zero total
        assert_eq!(
            Money::apportion_minor(0, &[1, 2, 3]).unwrap(),
            vec![0, 0, 0]
        );

        // Extreme i64::MIN with u64::MAX weights without u128 overflow
        let extreme = Money::apportion_minor(i64::MIN, &[u64::MAX, u64::MAX]).unwrap();
        assert_eq!(extreme.len(), 2);
        assert_eq!(extreme[0] + extreme[1], i64::MIN);

        // Invalid weights rejected
        assert_eq!(
            Money::apportion_minor(100, &[]),
            Err(TypesError::InvalidAllocationWeights)
        );
        assert_eq!(
            Money::apportion_minor(100, &[0, 0]),
            Err(TypesError::InvalidAllocationWeights)
        );
    }

    #[test]
    fn currency_codes_scales_and_serde_roundtrip() {
        assert_eq!(Currency::USD.code(), "USD");
        assert_eq!(Currency::USD.minor_scale(), 2);
        assert_eq!(Currency::INR.code(), "INR");
        assert_eq!(Currency::INR.minor_scale(), 2);
        assert_eq!(Currency::EUR.code(), "EUR");
        assert_eq!(Currency::EUR.minor_scale(), 2);
        assert_eq!(Currency::GBP.code(), "GBP");
        assert_eq!(Currency::GBP.minor_scale(), 2);
        assert_eq!(Currency::USDT.code(), "USDT");
        assert_eq!(Currency::USDT.minor_scale(), 8);

        let json = serde_json::to_string(&Currency::USDT).unwrap();
        assert_eq!(json, "\"USDT\"");
        let parsed: Currency = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, Currency::USDT);
    }

    #[test]
    fn currency_from_str_uses_types_error_and_preserves_custom_scales() {
        // Default ISO-4217 and crypto scales serialize as plain ticker codes and round-trip losslessly
        for (input, expected_code, expected_scale, expected_json) in [
            ("usd", "USD", 2_u32, "\"USD\""),
            ("usdt", "USDT", 8_u32, "\"USDT\""),
            ("jpy", "JPY", 0_u32, "\"JPY\""),
            ("krw", "KRW", 0_u32, "\"KRW\""),
            ("kwd", "KWD", 3_u32, "\"KWD\""),
            ("bhd", "BHD", 3_u32, "\"BHD\""),
        ] {
            let c: Currency = input.parse().unwrap();
            assert_eq!(c.code(), expected_code);
            assert_eq!(c.minor_scale(), expected_scale);
            let json = serde_json::to_string(&c).unwrap();
            assert_eq!(json, expected_json);
            let roundtripped: Currency = serde_json::from_str(&json).unwrap();
            assert_eq!(roundtripped, c);
        }

        // Custom-scale currencies preserve minor_scale across FromStr and serde_json (including inside Money)
        let dai = Currency::try_new("dai", 8).unwrap();
        assert_eq!(dai.code(), "DAI");
        assert_eq!(dai.minor_scale(), 8);
        let dai_json = serde_json::to_string(&dai).unwrap();
        assert_eq!(dai_json, "\"DAI:8\"");
        assert_eq!(serde_json::from_str::<Currency>(&dai_json).unwrap(), dai);
        assert_eq!("DAI:8".parse::<Currency>().unwrap(), dai);

        let usd6 = Currency::try_new("USD", 6).unwrap();
        let m_usd6 = Money::from_minor_i64(1_500_000, usd6);
        let m_json = serde_json::to_string(&m_usd6).unwrap();
        let m_decoded: Money = serde_json::from_str(&m_json).unwrap();
        assert_eq!(m_decoded, m_usd6);
        assert_eq!(m_decoded.currency.minor_scale(), 6);
        assert_eq!(m_decoded.to_minor_i64(), 1_500_000);

        // Invalid inputs return typed TypesError::InvalidCurrency
        assert!(matches!(
            "".parse::<Currency>(),
            Err(TypesError::InvalidCurrency(_))
        ));
        assert!(matches!(
            "TOOLONGCODE".parse::<Currency>(),
            Err(TypesError::InvalidCurrency(_))
        ));
        assert!(matches!(
            "USD$".parse::<Currency>(),
            Err(TypesError::InvalidCurrency(_))
        ));
        assert!(matches!(
            "USD:29".parse::<Currency>(),
            Err(TypesError::InvalidCurrency(_))
        ));
        assert!(matches!(
            "USD:".parse::<Currency>(),
            Err(TypesError::InvalidCurrency(_))
        ));
        assert!(matches!(
            "USD:abc".parse::<Currency>(),
            Err(TypesError::InvalidCurrency(_))
        ));
        assert!(matches!(
            "USD :6".parse::<Currency>(),
            Err(TypesError::InvalidCurrency(_))
        ));
        assert!(matches!(
            "DAI:8:2".parse::<Currency>(),
            Err(TypesError::InvalidCurrency(_))
        ));
        assert!(matches!(
            Currency::try_new("", 2),
            Err(TypesError::InvalidCurrency(_))
        ));
        assert!(matches!(
            Currency::try_new("USD", 29),
            Err(TypesError::InvalidCurrency(_))
        ));
    }

    #[test]
    fn money_checked_arithmetic_and_minor_unit_conversions() {
        let a = Money::new(dec!(12.34), Currency::USD);
        let b = Money::new(dec!(7.66), Currency::USD);
        let sum = a.checked_add(b).unwrap();
        assert_eq!(sum, Money::new(dec!(20.00), Currency::USD));
        assert_eq!(sum.to_minor_i64(), 2000);
        assert_eq!(Money::from_minor_i64(2000, Currency::USD), sum);

        let diff = a.checked_sub(b).unwrap();
        assert_eq!(diff, Money::new(dec!(4.68), Currency::USD));
        assert_eq!(diff.to_minor_i64(), 468);

        let inr = Money::new(dec!(100.00), Currency::INR);
        assert_eq!(
            a.checked_add(inr),
            Err(TypesError::CurrencyMismatch {
                expected: Currency::USD,
                actual: Currency::INR,
            })
        );
        assert_eq!(
            a.checked_sub(inr),
            Err(TypesError::CurrencyMismatch {
                expected: Currency::USD,
                actual: Currency::INR,
            })
        );

        let crypto = Money::from_minor_i64(123_456_789, Currency::USDT);
        assert_eq!(crypto.amount, dec!(1.23456789));
        assert_eq!(crypto.to_minor_i64(), 123_456_789);
    }

    #[test]
    fn price_enforces_strictly_positive_invariant() {
        let p = Price::try_new(dec!(150.25)).unwrap();
        assert_eq!(p.as_decimal(), dec!(150.25));

        let from_m = Price::from_mantissa(15_025, 2).unwrap();
        assert_eq!(from_m, p);

        assert_eq!(
            Price::try_new(dec!(0)),
            Err(TypesError::NonPositivePrice(dec!(0)))
        );
        assert_eq!(
            Price::try_new(dec!(-1.5)),
            Err(TypesError::NonPositivePrice(dec!(-1.5)))
        );
        assert_eq!(
            Price::from_mantissa(0, 2),
            Err(TypesError::NonPositivePrice(dec!(0)))
        );
        assert!(serde_json::from_str::<Price>("\"-5.00\"").is_err());
    }

    #[test]
    fn qty_and_side_expose_signed_semantics() {
        let zero = Qty::new(dec!(0));
        assert!(zero.is_zero());
        assert!(!zero.is_long());
        assert!(!zero.is_short());
        assert_eq!(zero.as_decimal(), dec!(0));

        let long = Qty::new(dec!(2.5));
        assert!(!long.is_zero());
        assert!(long.is_long());
        assert!(!long.is_short());
        assert_eq!(long.abs(), long);
        assert_eq!(long.as_decimal(), dec!(2.5));

        let short = Qty::new(dec!(-2.5));
        assert!(!short.is_zero());
        assert!(!short.is_long());
        assert!(short.is_short());
        assert_eq!(short.abs(), long);
        assert_eq!(short.as_decimal(), dec!(-2.5));

        assert_eq!(Side::Buy.sign(), dec!(1));
        assert_eq!(Side::Sell.sign(), dec!(-1));
    }

    #[test]
    fn try_to_minor_i64_rejects_high_scale_overflow() {
        let wei = Currency::try_new("WEI", 18).unwrap();
        let big = Money::new(dec!(10), wei);
        assert_eq!(big.try_to_minor_i64(), Err(TypesError::ArithmeticOverflow));
        let ok = Money::new(dec!(1), wei);
        assert_eq!(ok.try_to_minor_i64().unwrap(), 1_000_000_000_000_000_000);
    }

    #[test]
    fn a_currency_begins_with_the_chosen_amount_or_100000() {
        let mut cash = StartingCash::default();
        assert_eq!(
            cash.of(Currency::USD),
            Money::new(dec!(100000), Currency::USD)
        );
        cash.choose(Money::new(dec!(500000), Currency::INR))
            .unwrap();
        assert_eq!(cash.of(Currency::INR).amount, dec!(500000));
        assert_eq!(cash.of(Currency::USD).amount, dec!(100000));
        assert_eq!(cash.chosen(Currency::USD), None);
        for amount in [dec!(0), dec!(-1)] {
            assert!(cash.choose(Money::new(amount, Currency::USD)).is_err());
        }
        let twice = cash.choose(Money::new(dec!(1), Currency::INR)).unwrap_err();
        assert!(twice.contains("twice"), "{twice}");
        assert_eq!(cash.of(Currency::INR).amount, dec!(500000));
    }
}
