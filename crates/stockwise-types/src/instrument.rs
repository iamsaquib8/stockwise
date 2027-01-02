//! Canonical `InstrumentId`, `AssetClass`, `OptionRight`, and `InstrumentSpec`.

use crate::error::TypesError;
use crate::money::{Currency, Price, Qty};
use crate::quote_unit::QuoteUnit;
use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::str::FromStr;

/// Uppercase `VENUE:SYMBOL` identifier (shorthand `"AAPL"` normalizes to `"AUTO:AAPL"`).
///
/// It keeps the name it was given, which decides where quotes and broker orders go. Two names of
/// one listing (`NSE:INFY` and `INFY.NS`) are equal, sort alike and are the same map key, so
/// positions, limits and orders cannot tell them apart. See [`Self::canonical`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct InstrumentId {
    venue: Box<str>,
    symbol: Box<str>,
    known: Option<Box<Known>>,
}

/// Boxed as a whole, to keep the identifier and the errors that hold it small.
#[derive(Debug, Clone, Default)]
struct Known {
    /// Yahoo ticker of the listing, when this name is not already `AUTO:` and that ticker.
    ticker: Option<String>,
    /// What the price feed quotes the listing in, once it has said so. Two names stay equal
    /// whatever is known here, so do not read it from a map key that may be older.
    unit: Option<QuoteUnit>,
}

const AUTO: &str = "AUTO";

impl PartialEq for InstrumentId {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Eq for InstrumentId {}

impl PartialOrd for InstrumentId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for InstrumentId {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key().cmp(&other.key())
    }
}

impl Hash for InstrumentId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key().hash(state);
    }
}

impl InstrumentId {
    fn new(venue: &str, symbol: &str) -> Self {
        let mut id = Self {
            venue: venue.to_ascii_uppercase().into(),
            symbol: symbol.to_ascii_uppercase().into(),
            known: None,
        };
        id.known = id.listing_ticker().map(|ticker| {
            Box::new(Known {
                ticker: Some(ticker),
                unit: None,
            })
        });
        id
    }

    fn key(&self) -> (&str, &str) {
        match self.known.as_deref() {
            Some(Known {
                ticker: Some(ticker),
                ..
            }) => (AUTO, ticker),
            _ => (&self.venue, &self.symbol),
        }
    }

    /// The one name used for this listing wherever it is stored (`NASDAQ:AAPL` -> `AUTO:AAPL`,
    /// `NSE:INFY` -> `AUTO:INFY.NS`).
    #[must_use]
    pub fn canonical(&self) -> Self {
        let (venue, symbol) = self.key();
        let id = Self {
            venue: venue.into(),
            symbol: symbol.into(),
            known: None,
        };
        match self.unit() {
            Some(unit) => id.with_unit(unit),
            None => id,
        }
    }

    /// This listing with what the price feed quotes it in. Every tick, bar and dividend of the
    /// feed names its instrument like this; the text form of an identifier leaves it out.
    #[must_use]
    pub fn with_unit(mut self, unit: QuoteUnit) -> Self {
        self.known.get_or_insert_default().unit = Some(unit);
        self
    }

    /// See [`Self::with_unit`].
    #[must_use]
    pub fn unit(&self) -> Option<QuoteUnit> {
        self.known.as_ref()?.unit
    }

    /// `ids` without the later names of a listing that is already in the list.
    #[must_use]
    pub fn one_per_listing(mut ids: Vec<Self>) -> Vec<Self> {
        let mut seen = BTreeSet::new();
        ids.retain(|id| seen.insert(id.clone()));
        ids
    }

    /// Whether this is the name [`Self::canonical`] gives.
    #[must_use]
    pub fn is_canonical(&self) -> bool {
        self.known.as_ref().is_none_or(|k| k.ticker.is_none())
    }

    /// Construct a validated, uppercase-normalized `InstrumentId` from explicit `venue` and `symbol`.
    pub fn try_new(venue: &str, symbol: &str) -> Result<Self, TypesError> {
        let raw = format!("{venue}:{symbol}");
        Self::validate_segment(venue, &raw)?;
        Self::validate_segment(symbol, &raw)?;
        Ok(Self::new(venue, symbol))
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
        let sym = self.symbol();
        matches!(self.venue(), "NSE" | "NSE_EQ" | "BSE" | "BSE_EQ")
            || sym.ends_with(".NS")
            || sym.ends_with(".BO")
            || self.is_indian_index()
    }

    /// Return `true` when this instrument refers to an AMFI mutual fund scheme (`AMFI:<code_or_isin>`).
    #[cfg(feature = "personal")]
    #[must_use]
    pub fn is_amfi_fund(&self) -> bool {
        self.venue() == "AMFI"
    }

    /// Whether the symbol is an NSE or BSE index (`^NSEI`, `^BSESN`, `^CNXIT`).
    pub(crate) fn is_indian_index(&self) -> bool {
        ["^NSE", "^BSE", "^CNX", "^INDIAVIX"]
            .iter()
            .any(|prefix| self.symbol().starts_with(prefix))
    }

    /// [`Self::quote_currency`], or `fallback` when it is not known.
    #[must_use]
    pub fn infer_currency(&self, fallback: Currency) -> Currency {
        self.quote_currency().unwrap_or(fallback)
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
                Ok(Self::new(venue, symbol))
            }
            None => {
                Self::validate_segment(trimmed, raw)?;
                Ok(Self::new(AUTO, trimmed))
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
    fn every_name_of_a_listing_is_one_instrument_and_other_listings_are_not() {
        let id = |s: &str| s.parse::<InstrumentId>().unwrap();
        // Names in one row are one instrument; no two rows are.
        let rows: &[&[&str]] = &[
            &[
                "AAPL",
                "AUTO:AAPL",
                "YAHOO:AAPL",
                "NASDAQ:AAPL",
                "NYSE:AAPL",
                "ALPACA:AAPL",
            ],
            &[
                "INFY.NS",
                "NSE:INFY",
                "NSE_EQ:INFY",
                "NSE:INFY.NS",
                "YAHOO:INFY.NS",
                "ZERODHA:INFY.NS",
            ],
            &["INFY.BO", "BSE:INFY", "BSE:INFY.BO"],
            &["INFY", "NYSE:INFY"],
            &["RELIANCE.BO", "BSE:RELIANCE"],
            &["RELIANCE.NS", "NSE:RELIANCE"],
            &["M&M.NS", "NSE:M&M"],
            &["^NSEI", "NSE:^NSEI"],
            &["VOD.L", "LON:VOD", "LSE:VOD"],
            &["VOD", "NASDAQ:VOD"],
            &["0005.HK", "HKEX:5", "SEHK:0005"],
            &["RCI-B.TO", "TSX:RCI.B"],
            &["BTC-USD", "YAHOO:BTC-USD"],
            &["COINBASE:BTC-USD"],
            &["BINANCE:BTCUSDT"],
            &["ALPACA:BTC-USD"],
            // A broker that trades on several exchanges does not say which one is meant.
            &["ZERODHA:INFY"],
            &["IBKR:INFY"],
            &["NSE-RAW:INFY"],
            &["BLAH:AAPL"],
        ];
        for (i, a) in rows.iter().enumerate() {
            for (j, b) in rows.iter().enumerate() {
                for (x, y) in a.iter().flat_map(|x| b.iter().map(move |y| (id(x), id(y)))) {
                    assert_eq!(x == y, i == j, "{x} and {y}");
                    assert_eq!(x.cmp(&y).is_eq(), i == j, "{x} and {y}");
                    if i == j {
                        assert_eq!(x.canonical().to_string(), y.canonical().to_string());
                        assert_eq!(x.quote_currency(), y.quote_currency(), "{x} and {y}");
                    }
                }
            }
            for name in *a {
                let again = id(&id(name).canonical().to_string());
                assert!(again.is_canonical() && again == id(name), "{name}");
            }
        }
        let list = ["NSE:INFY", "AAPL", "INFY.NS", "INFY.BO"].map(id).to_vec();
        let names: Vec<_> = InstrumentId::one_per_listing(list)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(names, ["NSE:INFY", "AUTO:AAPL", "AUTO:INFY.BO"]);
        // The name typed still says where to route.
        assert_eq!(id("alpaca:aapl").to_string(), "ALPACA:AAPL");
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
        assert_eq!(bare.infer_currency(Currency::INR), Currency::USD);
    }
}
