//! Read-only derivative contract, quote, and option chain domain types.
//!
//! All prices, strikes, quantities, lot/tick sizes, volumes, and open interest use exact
//! `rust_decimal::Decimal` (never `f64`). Timestamps distinguish exchange quote time
//! (`quoted_ts_ns`), snapshot server time (`server_ts_ns`), and local fetch time
//! (`fetched_ts_ns`) so missing exchange timestamps are never fabricated.

use crate::error::TypesError;
use crate::instrument::{AssetClass, InstrumentId, OptionRight};
use crate::money::{Currency, Price, Qty};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// Contract metadata for a listed future or vanilla option.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DerivativeContract {
    /// Venue-scoped contract identifier (e.g. `NFO:NIFTY30DEC2526100CE`).
    pub id: InstrumentId,
    /// Underlying index or equity identifier (e.g. `NSE_INDEX:NIFTY`, `NSE:RELIANCE`).
    pub underlying: InstrumentId,
    /// Contract terms (`Future` or `OptionContract`).
    pub asset_class: AssetClass,
    /// Settlement / quote currency (e.g. `INR`).
    pub quote_currency: Currency,
    /// Minimum tradable contract lot size (`> 0`).
    pub lot_size: Qty,
    /// Minimum valid price increment (`> 0`).
    pub tick_size: Price,
    /// Optional moneyness label supplied by the venue (e.g. `"ITM2"`, `"ATM"`, `"OTM2"`).
    pub label: Option<String>,
}

impl DerivativeContract {
    /// Validate contract metadata invariants.
    pub fn validate(&self) -> Result<(), TypesError> {
        if self.id.venue().is_empty() || self.id.symbol().is_empty() {
            return Err(TypesError::InvalidInstrumentId(self.id.to_string()));
        }
        if self.underlying.venue().is_empty() || self.underlying.symbol().is_empty() {
            return Err(TypesError::InvalidInstrumentId(self.underlying.to_string()));
        }
        match self.asset_class {
            AssetClass::Future { .. } => {}
            AssetClass::OptionContract { strike, .. } => {
                if strike.as_decimal() <= Decimal::ZERO {
                    return Err(TypesError::NonPositivePrice(strike.as_decimal()));
                }
            }
            other => {
                return Err(TypesError::InvalidDerivativeContract(format!(
                    "{} has non-derivative asset class {other:?}",
                    self.id
                )));
            }
        }
        if self.lot_size.as_decimal() <= Decimal::ZERO {
            return Err(TypesError::InvalidLotSize(self.lot_size.as_decimal()));
        }
        if self.tick_size.as_decimal() <= Decimal::ZERO {
            return Err(TypesError::NonPositivePrice(self.tick_size.as_decimal()));
        }
        Ok(())
    }

    /// Contract expiry date when `asset_class` is `Future` or `OptionContract`.
    #[must_use]
    pub fn expiry(&self) -> Option<NaiveDate> {
        match self.asset_class {
            AssetClass::Future { expiry } | AssetClass::OptionContract { expiry, .. } => {
                Some(expiry)
            }
            _ => None,
        }
    }
}

/// Read-only quote snapshot for a single future or option contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContractQuote {
    /// Contract specification and identifier.
    pub contract: DerivativeContract,
    /// Last traded price (`None` when absent or reported as zero by the venue).
    pub ltp: Option<Price>,
    /// Best bid price (`None` when absent or zero).
    pub bid: Option<Price>,
    /// Best ask price (`None` when absent or zero).
    pub ask: Option<Price>,
    /// Best bid quantity (`>= 0`).
    pub bid_qty: Option<Qty>,
    /// Best ask quantity (`>= 0`).
    pub ask_qty: Option<Qty>,
    /// Session open price (`None` when absent or zero).
    pub open: Option<Price>,
    /// Session high price (`None` when absent or zero).
    pub high: Option<Price>,
    /// Session low price (`None` when absent or zero).
    pub low: Option<Price>,
    /// Previous session close price (`None` when absent or zero).
    pub prev_close: Option<Price>,
    /// Session traded volume (`>= 0`).
    pub volume: Option<Decimal>,
    /// Open interest reported by the venue (`>= 0`).
    pub open_interest: Option<Decimal>,
    /// Per-contract exchange quote/trade timestamp in UTC nanoseconds, if provided by the venue.
    ///
    /// Always `None` when the venue does not report a per-contract timestamp (e.g. OpenAlgo).
    pub quoted_ts_ns: Option<i64>,
    /// Snapshot-level server timestamp in UTC nanoseconds, if provided by the venue.
    pub server_ts_ns: Option<i64>,
    /// Local UTC timestamp in nanoseconds when StockWise received this snapshot.
    pub fetched_ts_ns: i64,
}

impl ContractQuote {
    /// Validate contract metadata, positive prices, uncrossed top-of-book, and non-negative
    /// sizes, volume, and open interest.
    pub fn validate(&self) -> Result<(), TypesError> {
        self.contract.validate()?;
        for px in [
            self.ltp,
            self.bid,
            self.ask,
            self.open,
            self.high,
            self.low,
            self.prev_close,
        ]
        .into_iter()
        .flatten()
        {
            if px.as_decimal() <= Decimal::ZERO {
                return Err(TypesError::NonPositivePrice(px.as_decimal()));
            }
        }
        if let (Some(bid), Some(ask)) = (self.bid, self.ask)
            && bid > ask
        {
            return Err(TypesError::CrossedBook {
                bid: bid.as_decimal(),
                ask: ask.as_decimal(),
            });
        }
        for qty in [self.bid_qty, self.ask_qty].into_iter().flatten() {
            if qty.as_decimal() < Decimal::ZERO {
                return Err(TypesError::NegativeQuantity(qty.as_decimal()));
            }
        }
        if let Some(volume) = self.volume
            && volume < Decimal::ZERO
        {
            return Err(TypesError::NegativeVolume(volume));
        }
        if let Some(oi) = self.open_interest
            && oi < Decimal::ZERO
        {
            return Err(TypesError::NegativeQuantity(oi));
        }
        Ok(())
    }

    /// Top-of-book spread (`ask - bid`), if both sides are present.
    #[must_use]
    pub fn spread(&self) -> Option<Decimal> {
        self.ask?.as_decimal().checked_sub(self.bid?.as_decimal())
    }

    /// Top-of-book midpoint (`(bid + ask) / 2`), if both sides are present.
    #[must_use]
    pub fn mid(&self) -> Option<Decimal> {
        let bid = self.bid?.as_decimal();
        let ask = self.ask?.as_decimal();
        if let Some(sum) = bid.checked_add(ask) {
            Some(sum / Decimal::TWO)
        } else {
            (bid / Decimal::TWO).checked_add(ask / Decimal::TWO)
        }
    }
}

/// One strike row pairing an optional call quote and optional put quote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionChainRow {
    /// Option strike price (`> 0`).
    pub strike: Price,
    /// Call (`CE`) leg at this strike, if quoted/present.
    pub call: Option<ContractQuote>,
    /// Put (`PE`) leg at this strike, if quoted/present.
    pub put: Option<ContractQuote>,
}

impl OptionChainRow {
    /// Validate strike positivity and that present call/put legs match the row strike and right.
    pub fn validate(&self) -> Result<(), TypesError> {
        if self.strike.as_decimal() <= Decimal::ZERO {
            return Err(TypesError::NonPositivePrice(self.strike.as_decimal()));
        }
        for (leg, expected_right) in [
            (self.call.as_ref(), OptionRight::Call),
            (self.put.as_ref(), OptionRight::Put),
        ] {
            if let Some(quote) = leg {
                quote.validate()?;
                match quote.contract.asset_class {
                    AssetClass::OptionContract { strike, right, .. } => {
                        if right != expected_right {
                            return Err(TypesError::InvalidDerivativeContract(format!(
                                "{} expected {expected_right:?} leg, got {right:?}",
                                quote.contract.id
                            )));
                        }
                        if strike != self.strike {
                            return Err(TypesError::InvalidDerivativeContract(format!(
                                "{} strike {strike} does not match row strike {}",
                                quote.contract.id, self.strike
                            )));
                        }
                    }
                    other => {
                        return Err(TypesError::InvalidDerivativeContract(format!(
                            "{} in option chain row has asset class {other:?}",
                            quote.contract.id
                        )));
                    }
                }
            }
        }
        Ok(())
    }
}

/// Complete read-only option chain snapshot for one underlying and expiry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionChain {
    /// Underlying index or equity identifier.
    pub underlying: InstrumentId,
    /// Contract expiry date.
    pub expiry: NaiveDate,
    /// Underlying last traded price, if reported and positive.
    pub underlying_ltp: Option<Price>,
    /// Underlying previous close price, if reported and positive.
    pub underlying_prev_close: Option<Price>,
    /// At-the-money strike reported by the venue, if present and positive.
    pub atm_strike: Option<Price>,
    /// Expiry timestamp in UTC nanoseconds, if provided by the venue.
    pub expiry_ts_ns: Option<i64>,
    /// Snapshot-level server timestamp in UTC nanoseconds, if provided by the venue.
    pub server_ts_ns: Option<i64>,
    /// Local UTC timestamp in nanoseconds when StockWise received this snapshot.
    pub fetched_ts_ns: i64,
    /// Source venue identifier (e.g. `"openalgo"`).
    pub source: String,
    /// Strike rows ordered by ascending strike price.
    pub rows: Vec<OptionChainRow>,
}

impl OptionChain {
    /// Validate chain metadata, strike ordering/uniqueness, and every leg's underlying and expiry.
    pub fn validate(&self) -> Result<(), TypesError> {
        if self.underlying.venue().is_empty() || self.underlying.symbol().is_empty() {
            return Err(TypesError::InvalidInstrumentId(self.underlying.to_string()));
        }
        for px in [
            self.underlying_ltp,
            self.underlying_prev_close,
            self.atm_strike,
        ]
        .into_iter()
        .flatten()
        {
            if px.as_decimal() <= Decimal::ZERO {
                return Err(TypesError::NonPositivePrice(px.as_decimal()));
            }
        }
        let mut prev_strike: Option<Price> = None;
        for row in &self.rows {
            row.validate()?;
            if let Some(prev) = prev_strike
                && row.strike <= prev
            {
                return Err(TypesError::InvalidDerivativeContract(format!(
                    "option chain strikes must be strictly ascending: {prev} before {}",
                    row.strike
                )));
            }
            prev_strike = Some(row.strike);
            for leg in [row.call.as_ref(), row.put.as_ref()].into_iter().flatten() {
                if leg.contract.underlying != self.underlying {
                    return Err(TypesError::InstrumentMismatch {
                        expected: self.underlying.clone(),
                        actual: leg.contract.underlying.clone(),
                    });
                }
                if leg.contract.expiry() != Some(self.expiry) {
                    return Err(TypesError::InvalidDerivativeContract(format!(
                        "{} expiry {:?} does not match chain expiry {}",
                        leg.contract.id,
                        leg.contract.expiry(),
                        self.expiry
                    )));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn expiry() -> NaiveDate {
        NaiveDate::from_ymd_opt(2025, 12, 30).unwrap()
    }

    fn option_quote(right: OptionRight, strike: Decimal) -> ContractQuote {
        let suffix = match right {
            OptionRight::Call => "CE",
            OptionRight::Put => "PE",
        };
        let contract = DerivativeContract {
            id: format!("NFO:NIFTY30DEC25{strike}{suffix}").parse().unwrap(),
            underlying: "NSE_INDEX:NIFTY".parse().unwrap(),
            asset_class: AssetClass::OptionContract {
                expiry: expiry(),
                strike: Price::try_new(strike).unwrap(),
                right,
            },
            quote_currency: Currency::INR,
            lot_size: Qty::new(dec!(65)),
            tick_size: Price::try_new(dec!(0.05)).unwrap(),
            label: Some("ATM".into()),
        };
        ContractQuote {
            contract,
            ltp: Some(Price::try_new(dec!(120.50)).unwrap()),
            bid: Some(Price::try_new(dec!(120.25)).unwrap()),
            ask: Some(Price::try_new(dec!(120.75)).unwrap()),
            bid_qty: Some(Qty::new(dec!(130))),
            ask_qty: Some(Qty::new(dec!(65))),
            open: Some(Price::try_new(dec!(115.00)).unwrap()),
            high: Some(Price::try_new(dec!(130.00)).unwrap()),
            low: Some(Price::try_new(dec!(110.00)).unwrap()),
            prev_close: Some(Price::try_new(dec!(118.00)).unwrap()),
            volume: Some(dec!(10000)),
            open_interest: Some(dec!(50000)),
            quoted_ts_ns: None,
            server_ts_ns: Some(1_766_115_900_000_000_000),
            fetched_ts_ns: 1_766_115_901_000_000_000,
        }
    }

    #[test]
    fn valid_option_chain_roundtrips_json_with_exact_decimals() {
        let strike = Price::try_new(dec!(26200)).unwrap();
        let chain = OptionChain {
            underlying: "NSE_INDEX:NIFTY".parse().unwrap(),
            expiry: expiry(),
            underlying_ltp: Some(Price::try_new(dec!(26215.55)).unwrap()),
            underlying_prev_close: Some(Price::try_new(dec!(26150.30)).unwrap()),
            atm_strike: Some(strike),
            expiry_ts_ns: Some(1_767_087_000_000_000_000),
            server_ts_ns: Some(1_766_115_900_000_000_000),
            fetched_ts_ns: 1_766_115_901_000_000_000,
            source: "openalgo".into(),
            rows: vec![OptionChainRow {
                strike,
                call: Some(option_quote(OptionRight::Call, dec!(26200))),
                put: Some(option_quote(OptionRight::Put, dec!(26200))),
            }],
        };
        assert!(chain.validate().is_ok());
        assert_eq!(
            chain.rows[0].call.as_ref().unwrap().spread(),
            Some(dec!(0.50))
        );
        assert_eq!(
            chain.rows[0].call.as_ref().unwrap().mid(),
            Some(dec!(120.50))
        );

        let encoded = serde_json::to_string(&chain).unwrap();
        let decoded: OptionChain = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, chain);
    }

    #[test]
    fn derivative_contract_and_quote_reject_invalid_invariants() {
        let mut spot = option_quote(OptionRight::Call, dec!(26200));
        spot.contract.asset_class = AssetClass::SpotEquity;
        assert!(matches!(
            spot.validate(),
            Err(TypesError::InvalidDerivativeContract(_))
        ));

        let mut bad_lot = option_quote(OptionRight::Call, dec!(26200));
        bad_lot.contract.lot_size = Qty::new(dec!(0));
        assert_eq!(bad_lot.validate(), Err(TypesError::InvalidLotSize(dec!(0))));

        let mut crossed = option_quote(OptionRight::Call, dec!(26200));
        crossed.bid = Some(Price::try_new(dec!(121.00)).unwrap());
        crossed.ask = Some(Price::try_new(dec!(120.00)).unwrap());
        assert_eq!(
            crossed.validate(),
            Err(TypesError::CrossedBook {
                bid: dec!(121.00),
                ask: dec!(120.00),
            })
        );

        let mut neg_oi = option_quote(OptionRight::Call, dec!(26200));
        neg_oi.open_interest = Some(dec!(-10));
        assert_eq!(
            neg_oi.validate(),
            Err(TypesError::NegativeQuantity(dec!(-10)))
        );

        let mut neg_vol = option_quote(OptionRight::Call, dec!(26200));
        neg_vol.volume = Some(dec!(-1));
        assert_eq!(
            neg_vol.validate(),
            Err(TypesError::NegativeVolume(dec!(-1)))
        );
    }

    #[test]
    fn option_chain_rejects_mismatched_leg_right_strike_expiry_or_order() {
        let strike = Price::try_new(dec!(26200)).unwrap();
        let wrong_right = OptionChainRow {
            strike,
            call: Some(option_quote(OptionRight::Put, dec!(26200))),
            put: None,
        };
        assert!(matches!(
            wrong_right.validate(),
            Err(TypesError::InvalidDerivativeContract(_))
        ));

        let wrong_strike = OptionChainRow {
            strike,
            call: Some(option_quote(OptionRight::Call, dec!(26300))),
            put: None,
        };
        assert!(matches!(
            wrong_strike.validate(),
            Err(TypesError::InvalidDerivativeContract(_))
        ));

        let mut wrong_expiry = option_quote(OptionRight::Call, dec!(26200));
        wrong_expiry.contract.asset_class = AssetClass::OptionContract {
            expiry: NaiveDate::from_ymd_opt(2026, 1, 27).unwrap(),
            strike,
            right: OptionRight::Call,
        };
        let chain = OptionChain {
            underlying: "NSE_INDEX:NIFTY".parse().unwrap(),
            expiry: expiry(),
            underlying_ltp: None,
            underlying_prev_close: None,
            atm_strike: None,
            expiry_ts_ns: None,
            server_ts_ns: None,
            fetched_ts_ns: 1,
            source: "openalgo".into(),
            rows: vec![OptionChainRow {
                strike,
                call: Some(wrong_expiry),
                put: None,
            }],
        };
        assert!(matches!(
            chain.validate(),
            Err(TypesError::InvalidDerivativeContract(_))
        ));

        let dup = OptionChain {
            rows: vec![
                OptionChainRow {
                    strike,
                    call: Some(option_quote(OptionRight::Call, dec!(26200))),
                    put: None,
                },
                OptionChainRow {
                    strike,
                    call: None,
                    put: Some(option_quote(OptionRight::Put, dec!(26200))),
                },
            ],
            ..chain
        };
        assert!(matches!(
            dup.validate(),
            Err(TypesError::InvalidDerivativeContract(_))
        ));
    }

    #[test]
    fn future_contract_quote_accepts_zero_free_fields_and_none_quoted_ts() {
        let contract = DerivativeContract {
            id: "NFO:NIFTY30DEC25FUT".parse().unwrap(),
            underlying: "NSE_INDEX:NIFTY".parse().unwrap(),
            asset_class: AssetClass::Future { expiry: expiry() },
            quote_currency: Currency::INR,
            lot_size: Qty::new(dec!(65)),
            tick_size: Price::try_new(dec!(0.05)).unwrap(),
            label: None,
        };
        let quote = ContractQuote {
            contract,
            ltp: None,
            bid: None,
            ask: None,
            bid_qty: None,
            ask_qty: None,
            open: None,
            high: None,
            low: None,
            prev_close: None,
            volume: Some(dec!(0)),
            open_interest: Some(dec!(0)),
            quoted_ts_ns: None,
            server_ts_ns: None,
            fetched_ts_ns: 123,
        };
        assert!(quote.validate().is_ok());
        assert_eq!(quote.spread(), None);
        assert_eq!(quote.mid(), None);
    }
}
