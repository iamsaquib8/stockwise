//! Canonical `InstrumentId`, `AssetClass`, `OptionRight`, and `InstrumentSpec`.

use crate::error::TypesError;
use crate::money::{Currency, Price, Qty};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// Canonical uppercase `VENUE:SYMBOL` identifier (shorthand `"AAPL"` normalizes to `"AUTO:AAPL"`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct InstrumentId {
    venue: String,
    symbol: String,
}

impl InstrumentId {
    /// Construct a validated, uppercase-normalized `InstrumentId` from explicit `venue` and `symbol`.
    pub fn try_new(venue: &str, symbol: &str) -> Result<Self, TypesError> {
        let raw = format!("{venue}:{symbol}");
        Self::validate_segment(venue, &raw)?;
        Self::validate_segment(symbol, &raw)?;
        Ok(Self {
            venue: venue.to_ascii_uppercase(),
            symbol: symbol.to_ascii_uppercase(),
        })
    }

    /// Normalized uppercase venue identifier (e.g. `"BINANCE"`, `"AUTO"`).
    pub fn venue(&self) -> &str {
        &self.venue
    }

    /// Normalized uppercase symbol identifier (e.g. `"BTCUSDT"`, `"AAPL"`).
    pub fn symbol(&self) -> &str {
        &self.symbol
    }

    /// Return `true` when this instrument refers to an Indian (NSE/BSE) equity or benchmark index.
    #[must_use]
    pub fn is_indian_market(&self) -> bool {
        let venue = self.venue();
        let sym = self.symbol();
        venue == "NSE"
            || venue == "BSE"
            || sym.ends_with(".NS")
            || sym.ends_with(".BO")
            || matches!(
                sym,
                "^NSEI" | "^NSEBANK" | "^BSESN" | "^CNXIT" | "^INDIAVIX"
            )
    }

    /// Infer the natural quote/settlement currency from venue and symbol suffixes, falling back
    /// to `fallback` for ambiguous bare tickers (e.g. `AUTO:AAPL`).
    #[must_use]
    pub fn infer_currency(&self, fallback: Currency) -> Currency {
        let venue = self.venue();
        let sym = self.symbol();
        if venue == "BINANCE" || sym.ends_with("USDT") {
            Currency::USDT
        } else if venue == "COINBASE" || sym.ends_with("-USD") {
            Currency::USD
        } else if self.is_indian_market() {
            Currency::INR
        } else {
            fallback
        }
    }

    fn validate_segment(segment: &str, raw: &str) -> Result<(), TypesError> {
        if segment.is_empty() || !segment.bytes().all(|b| b.is_ascii_graphic() && b != b':') {
            return Err(TypesError::InvalidInstrumentId(raw.to_string()));
        }
        Ok(())
    }
}

impl fmt::Display for InstrumentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.venue, self.symbol)
    }
}

impl FromStr for InstrumentId {
    type Err = TypesError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(TypesError::InvalidInstrumentId(raw.to_string()));
        }
        match trimmed.split_once(':') {
            Some((venue, symbol)) => {
                Self::validate_segment(venue, raw)?;
                Self::validate_segment(symbol, raw)?;
                Ok(Self {
                    venue: venue.to_ascii_uppercase(),
                    symbol: symbol.to_ascii_uppercase(),
                })
            }
            None => {
                Self::validate_segment(trimmed, raw)?;
                Ok(Self {
                    venue: "AUTO".to_string(),
                    symbol: trimmed.to_ascii_uppercase(),
                })
            }
        }
    }
}

impl TryFrom<String> for InstrumentId {
    type Error = TypesError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl TryFrom<&str> for InstrumentId {
    type Error = TypesError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<InstrumentId> for String {
    fn from(id: InstrumentId) -> Self {
        id.to_string()
    }
}

/// Option payoff direction (`Call` or `Put`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum OptionRight {
    /// Right to buy the underlying at `strike`.
    Call,
    /// Right to sell the underlying at `strike`.
    Put,
}

/// Tradable instrument asset class and derivative contract terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum AssetClass {
    /// Cash equity share or ETF.
    SpotEquity,
    /// Spot crypto pair.
    SpotCrypto,
    /// Linear (quote-margined) perpetual swap.
    LinearPerp,
    /// Dated futures contract.
    Future {
        /// Contract expiration date.
        expiry: NaiveDate,
    },
    /// Vanilla option contract.
    OptionContract {
        /// Contract expiration date.
        expiry: NaiveDate,
        /// Option strike price (`> 0`).
        strike: Price,
        /// Call or put right.
        right: OptionRight,
    },
}

/// Full venue microstructure and contract specification for an instrument.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstrumentSpec {
    /// Canonical venue and symbol identifier.
    pub id: InstrumentId,
    /// Asset class and any dated derivative parameters.
    pub asset_class: AssetClass,
    /// Settlement / quote currency.
    pub quote_currency: Currency,
    /// Minimum valid price increment (`> 0`).
    pub tick_size: Price,
    /// Minimum valid order quantity increment (`> 0`).
    pub lot_size: Qty,
    /// Notional value multiplier per unit of quantity (`> 0`).
    pub multiplier: Decimal,
}

impl InstrumentSpec {
    /// Validate contract specification invariants (`tick_size > 0`, `lot_size > 0`, `multiplier > 0`).
    pub fn validate(&self) -> Result<(), TypesError> {
        if self.id.venue().is_empty() || self.id.symbol().is_empty() {
            return Err(TypesError::InvalidInstrumentId(self.id.to_string()));
        }
        if self.tick_size.as_decimal() <= Decimal::ZERO {
            return Err(TypesError::NonPositivePrice(self.tick_size.as_decimal()));
        }
        if let AssetClass::OptionContract { strike, .. } = self.asset_class
            && strike.as_decimal() <= Decimal::ZERO
        {
            return Err(TypesError::NonPositivePrice(strike.as_decimal()));
        }
        if self.lot_size.as_decimal() <= Decimal::ZERO {
            return Err(TypesError::InvalidLotSize(self.lot_size.as_decimal()));
        }
        if self.multiplier <= Decimal::ZERO {
            return Err(TypesError::InvalidMultiplier(self.multiplier));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::TypesError;
    use crate::money::{Currency, Price, Qty};
    use chrono::NaiveDate;
    use rust_decimal_macros::dec;
    use std::collections::BTreeMap;

    #[test]
    fn instrument_id_parses_shorthand_and_rejects_empty_segments() {
        let auto: InstrumentId = "aapl".parse().unwrap();
        assert_eq!(auto.venue(), "AUTO");
        assert_eq!(auto.symbol(), "AAPL");
        assert_eq!(auto.to_string(), "AUTO:AAPL");

        let explicit: InstrumentId = "binance:btcusdt".parse().unwrap();
        assert_eq!(explicit.venue(), "BINANCE");
        assert_eq!(explicit.symbol(), "BTCUSDT");

        assert!("BINANCE:".parse::<InstrumentId>().is_err());
        assert!(":BTCUSDT".parse::<InstrumentId>().is_err());
        assert!("   ".parse::<InstrumentId>().is_err());
        assert!("A:B:C".parse::<InstrumentId>().is_err());
        assert!("BIN ANCE:BTCUSDT".parse::<InstrumentId>().is_err());
    }

    #[test]
    fn instrument_id_serializes_cleanly_as_json_map_key() {
        let mut map = BTreeMap::new();
        map.insert("binance:btcusdt".parse::<InstrumentId>().unwrap(), 42_u32);
        let json = serde_json::to_string(&map).unwrap();
        assert_eq!(json, "{\"BINANCE:BTCUSDT\":42}");
        let decoded: BTreeMap<InstrumentId, u32> = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, map);
    }

    #[test]
    fn instrument_spec_validates_multiplier_and_lot_size_and_roundtrips_json() {
        let expiry = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        let strike = Price::try_new(dec!(200.00)).unwrap();

        let valid_opt = InstrumentSpec {
            id: "nse:nifty26dec200ce".parse().unwrap(),
            asset_class: AssetClass::OptionContract {
                expiry,
                strike,
                right: OptionRight::Call,
            },
            quote_currency: Currency::INR,
            tick_size: Price::try_new(dec!(0.05)).unwrap(),
            lot_size: Qty::new(dec!(25)),
            multiplier: dec!(1),
        };
        assert!(valid_opt.validate().is_ok());

        let json = serde_json::to_string(&valid_opt).unwrap();
        let decoded: InstrumentSpec = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, valid_opt);

        let mut bad_mult = valid_opt.clone();
        bad_mult.multiplier = dec!(0);
        assert_eq!(
            bad_mult.validate(),
            Err(TypesError::InvalidMultiplier(dec!(0)))
        );

        bad_mult.multiplier = dec!(-10);
        assert_eq!(
            bad_mult.validate(),
            Err(TypesError::InvalidMultiplier(dec!(-10)))
        );

        let mut bad_lot = valid_opt;
        bad_lot.lot_size = Qty::new(dec!(0));
        assert_eq!(bad_lot.validate(), Err(TypesError::InvalidLotSize(dec!(0))));

        bad_lot.lot_size = Qty::new(dec!(-1));
        assert_eq!(
            bad_lot.validate(),
            Err(TypesError::InvalidLotSize(dec!(-1)))
        );
    }

    #[test]
    fn indian_market_and_currency_inference() {
        for raw in [
            "NSE:RELIANCE",
            "BSE:TCS",
            "RELIANCE.NS",
            "500325.BO",
            "^NSEI",
            "^NSEBANK",
            "^BSESN",
        ] {
            let id: InstrumentId = raw.parse().unwrap();
            assert!(id.is_indian_market(), "{raw} should be Indian market");
            assert_eq!(id.infer_currency(Currency::USD), Currency::INR, "{raw}");
        }
        assert_eq!(
            "BINANCE:BTCUSDT"
                .parse::<InstrumentId>()
                .unwrap()
                .infer_currency(Currency::INR),
            Currency::USDT
        );
        assert_eq!(
            "COINBASE:ETH-USD"
                .parse::<InstrumentId>()
                .unwrap()
                .infer_currency(Currency::INR),
            Currency::USD
        );
        let bare: InstrumentId = "AAPL".parse().unwrap();
        assert!(!bare.is_indian_market());
        assert_eq!(bare.infer_currency(Currency::USD), Currency::USD);
    }
}
