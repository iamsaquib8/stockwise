//! Market data events: `SessionState`, `Tick`, `Bar`, `BookLevel`, `OrderBookL2`, and `MarketEvent`.

use crate::error::TypesError;
use crate::instrument::InstrumentId;
use crate::money::{Price, Qty};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// Trading session phase for an exchange or venue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SessionState {
    /// Pre-opening auction or extended pre-market trading.
    PreMarket,
    /// Primary continuous trading session.
    Regular,
    /// Extended after-hours trading session.
    PostMarket,
    /// Exchange closed / halted for trading.
    Closed,
}

/// Level-1 trade and top-of-book quote tick.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tick {
    /// Canonical venue and symbol identifier.
    pub instrument: InstrumentId,
    /// Event timestamp in UTC nanoseconds since Unix epoch.
    pub ts_ns: i64,
    /// Last traded (or reference) price (`> 0`).
    pub last: Price,
    /// Trade size (`>= 0`; `0` allowed for quote-only L1 updates).
    pub size: Qty,
    /// Best bid price, if available.
    pub bid: Option<Price>,
    /// Best ask price, if available.
    pub ask: Option<Price>,
    /// Venue trading session state.
    pub session: SessionState,
}

impl Tick {
    /// Validate Level-1 invariants: strictly positive prices, non-negative trade size,
    /// and uncrossed top-of-book (`bid <= ask`).
    pub fn validate_l1(&self) -> Result<(), TypesError> {
        if self.last.as_decimal() <= Decimal::ZERO {
            return Err(TypesError::NonPositivePrice(self.last.as_decimal()));
        }
        if self.size.as_decimal() < Decimal::ZERO {
            return Err(TypesError::NegativeQuantity(self.size.as_decimal()));
        }
        if let Some(bid) = self.bid
            && bid.as_decimal() <= Decimal::ZERO
        {
            return Err(TypesError::NonPositivePrice(bid.as_decimal()));
        }
        if let Some(ask) = self.ask
            && ask.as_decimal() <= Decimal::ZERO
        {
            return Err(TypesError::NonPositivePrice(ask.as_decimal()));
        }
        if let (Some(bid), Some(ask)) = (self.bid, self.ask)
            && bid > ask
        {
            return Err(TypesError::CrossedBook {
                bid: bid.as_decimal(),
                ask: ask.as_decimal(),
            });
        }
        Ok(())
    }

    /// Top-of-book quoted spread (`ask - bid`), if both sides are present.
    pub fn spread(&self) -> Option<Decimal> {
        let bid = self.bid?.as_decimal();
        let ask = self.ask?.as_decimal();
        ask.checked_sub(bid)
    }

    /// Top-of-book mid price (`(bid + ask) / 2`), if both sides are present.
    pub fn mid(&self) -> Option<Decimal> {
        let bid = self.bid?.as_decimal();
        let ask = self.ask?.as_decimal();
        midpoint(bid, ask)
    }
}

/// Aggregated OHLCV candle bar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bar {
    /// Canonical venue and symbol identifier.
    pub instrument: InstrumentId,
    /// Bar opening timestamp in UTC nanoseconds.
    pub open_ts_ns: i64,
    /// Bar closing timestamp in UTC nanoseconds.
    pub close_ts_ns: i64,
    /// Opening price (`> 0`).
    pub open: Price,
    /// Highest traded price in bar (`>= max(open, close, low)`).
    pub high: Price,
    /// Lowest traded price in bar (`<= min(open, close, high)`).
    pub low: Price,
    /// Closing price (`> 0`).
    pub close: Price,
    /// Total traded volume (`>= 0`).
    pub volume: Decimal,
}

impl Bar {
    /// Validate timestamp ordering (`close_ts_ns >= open_ts_ns`), OHLC bounds
    /// (`low <= open, close <= high`), strictly positive prices, and non-negative volume.
    pub fn validate(&self) -> Result<(), TypesError> {
        for px in [self.open, self.high, self.low, self.close] {
            if px.as_decimal() <= Decimal::ZERO {
                return Err(TypesError::NonPositivePrice(px.as_decimal()));
            }
        }
        if self.close_ts_ns < self.open_ts_ns {
            return Err(TypesError::InvalidBarTimestamps {
                open_ts_ns: self.open_ts_ns,
                close_ts_ns: self.close_ts_ns,
            });
        }
        if self.high < self.open
            || self.high < self.close
            || self.high < self.low
            || self.low > self.open
            || self.low > self.close
        {
            return Err(TypesError::InvalidBarOhlc {
                open: self.open.as_decimal(),
                high: self.high.as_decimal(),
                low: self.low.as_decimal(),
                close: self.close.as_decimal(),
            });
        }
        if self.volume < Decimal::ZERO {
            return Err(TypesError::NegativeVolume(self.volume));
        }
        Ok(())
    }
}

/// Single price level in a Level-2 order book.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookLevel {
    /// Limit price at this book level (`> 0`).
    pub price: Price,
    /// Aggregated resting quantity at this level (`>= 0`).
    pub qty: Qty,
}

/// Level-2 aggregated order book snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderBookL2 {
    /// Canonical venue and symbol identifier.
    pub instrument: InstrumentId,
    /// Snapshot timestamp in UTC nanoseconds.
    pub ts_ns: i64,
    /// Bid price levels.
    pub bids: Vec<BookLevel>,
    /// Ask price levels.
    pub asks: Vec<BookLevel>,
}

impl OrderBookL2 {
    /// Highest bid price across active (`qty > 0`) `bids`, if any.
    pub fn best_bid(&self) -> Option<Price> {
        self.bids
            .iter()
            .filter(|level| level.qty.as_decimal() > Decimal::ZERO)
            .map(|level| level.price)
            .max()
    }

    /// Lowest ask price across active (`qty > 0`) `asks`, if any.
    pub fn best_ask(&self) -> Option<Price> {
        self.asks
            .iter()
            .filter(|level| level.qty.as_decimal() > Decimal::ZERO)
            .map(|level| level.price)
            .min()
    }

    /// Verify that all level prices are positive, all level quantities are non-negative,
    /// and `best_bid <= best_ask`.
    pub fn validate_not_crossed(&self) -> Result<(), TypesError> {
        for level in self.bids.iter().chain(self.asks.iter()) {
            if level.price.as_decimal() <= Decimal::ZERO {
                return Err(TypesError::NonPositivePrice(level.price.as_decimal()));
            }
            if level.qty.as_decimal() < Decimal::ZERO {
                return Err(TypesError::NegativeQuantity(level.qty.as_decimal()));
            }
        }
        if let (Some(bid), Some(ask)) = (self.best_bid(), self.best_ask())
            && bid > ask
        {
            return Err(TypesError::CrossedBook {
                bid: bid.as_decimal(),
                ask: ask.as_decimal(),
            });
        }
        Ok(())
    }

    /// Best quoted spread (`best_ask - best_bid`), or `None` if either side is empty.
    pub fn spread(&self) -> Option<Decimal> {
        let bid = self.best_bid()?.as_decimal();
        let ask = self.best_ask()?.as_decimal();
        ask.checked_sub(bid)
    }

    /// Best quoted mid price (`(best_bid + best_ask) / 2`), or `None` if either side is empty.
    pub fn mid(&self) -> Option<Decimal> {
        let bid = self.best_bid()?.as_decimal();
        let ask = self.best_ask()?.as_decimal();
        midpoint(bid, ask)
    }
}

fn midpoint(bid: Decimal, ask: Decimal) -> Option<Decimal> {
    if let Some(sum) = bid.checked_add(ask) {
        Some(sum / Decimal::TWO)
    } else {
        (bid / Decimal::TWO).checked_add(ask / Decimal::TWO)
    }
}

/// Unified streaming market data event published across `stockwise-bus`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MarketEvent {
    /// Level-1 trade / BBO tick.
    Tick(Tick),
    /// Aggregated OHLCV candle bar.
    Bar(Bar),
    /// Level-2 order book snapshot.
    BookSnapshot(OrderBookL2),
}

impl MarketEvent {
    /// Return the event's target `InstrumentId`.
    pub fn instrument(&self) -> &InstrumentId {
        match self {
            Self::Tick(tick) => &tick.instrument,
            Self::Bar(bar) => &bar.instrument,
            Self::BookSnapshot(book) => &book.instrument,
        }
    }

    /// Return the primary event timestamp in UTC nanoseconds (`close_ts_ns` for `Bar`).
    pub fn ts_ns(&self) -> i64 {
        match self {
            Self::Tick(tick) => tick.ts_ns,
            Self::Bar(bar) => bar.close_ts_ns,
            Self::BookSnapshot(book) => book.ts_ns,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn tick_and_orderbook_reject_negative_or_crossed_prices() {
        assert!(Price::try_new(dec!(-1.0)).is_err());
        let book = OrderBookL2 {
            instrument: "BINANCE:BTCUSDT".parse().unwrap(),
            ts_ns: 1_000,
            bids: vec![BookLevel {
                price: Price::try_new(dec!(105)).unwrap(),
                qty: Qty::new(dec!(1)),
            }],
            asks: vec![BookLevel {
                price: Price::try_new(dec!(104)).unwrap(),
                qty: Qty::new(dec!(1)),
            }],
        };
        assert!(matches!(
            book.validate_not_crossed(),
            Err(TypesError::CrossedBook { .. })
        ));
    }

    #[test]
    fn tick_l1_validation_and_quote_metrics() {
        let id: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let valid = Tick {
            instrument: id.clone(),
            ts_ns: 100,
            last: Price::try_new(dec!(190.50)).unwrap(),
            size: Qty::new(dec!(25)),
            bid: Some(Price::try_new(dec!(190.40)).unwrap()),
            ask: Some(Price::try_new(dec!(190.60)).unwrap()),
            session: SessionState::Regular,
        };
        assert!(valid.validate_l1().is_ok());
        assert_eq!(valid.spread(), Some(dec!(0.20)));
        assert_eq!(valid.mid(), Some(dec!(190.50)));

        let mut crossed = valid.clone();
        crossed.bid = Some(Price::try_new(dec!(190.75)).unwrap());
        assert_eq!(
            crossed.validate_l1(),
            Err(TypesError::CrossedBook {
                bid: dec!(190.75),
                ask: dec!(190.60),
            })
        );

        let mut neg_size = valid.clone();
        neg_size.size = Qty::new(dec!(-5));
        assert_eq!(
            neg_size.validate_l1(),
            Err(TypesError::NegativeQuantity(dec!(-5)))
        );

        let mut one_sided = valid;
        one_sided.ask = None;
        assert!(one_sided.validate_l1().is_ok());
        assert_eq!(one_sided.spread(), None);
        assert_eq!(one_sided.mid(), None);
    }

    #[test]
    fn orderbook_spread_mid_locked_unsorted_and_empty_sides() {
        let id: InstrumentId = "BINANCE:ETHUSDT".parse().unwrap();
        let book = OrderBookL2 {
            instrument: id.clone(),
            ts_ns: 2_000,
            // Deliberately unsorted to confirm best_bid / best_ask inspect full depth
            bids: vec![
                BookLevel {
                    price: Price::try_new(dec!(2998)).unwrap(),
                    qty: Qty::new(dec!(2)),
                },
                BookLevel {
                    price: Price::try_new(dec!(3000)).unwrap(),
                    qty: Qty::new(dec!(1.5)),
                },
            ],
            asks: vec![
                BookLevel {
                    price: Price::try_new(dec!(3004)).unwrap(),
                    qty: Qty::new(dec!(3)),
                },
                BookLevel {
                    price: Price::try_new(dec!(3002)).unwrap(),
                    qty: Qty::new(dec!(1.25)),
                },
            ],
        };
        assert!(book.validate_not_crossed().is_ok());
        assert_eq!(book.best_bid(), Some(Price::try_new(dec!(3000)).unwrap()));
        assert_eq!(book.best_ask(), Some(Price::try_new(dec!(3002)).unwrap()));
        assert_eq!(book.spread(), Some(dec!(2)));
        assert_eq!(book.mid(), Some(dec!(3001)));

        // Locked book (bid == ask) is not crossed and has zero spread
        let locked = OrderBookL2 {
            instrument: id.clone(),
            ts_ns: 2_001,
            bids: vec![BookLevel {
                price: Price::try_new(dec!(3000)).unwrap(),
                qty: Qty::new(dec!(1)),
            }],
            asks: vec![BookLevel {
                price: Price::try_new(dec!(3000)).unwrap(),
                qty: Qty::new(dec!(1)),
            }],
        };
        assert!(locked.validate_not_crossed().is_ok());
        assert_eq!(locked.spread(), Some(dec!(0)));
        assert_eq!(locked.mid(), Some(dec!(3000)));

        // Empty asks -> no spread or mid, not crossed
        let empty_asks = OrderBookL2 {
            instrument: id,
            ts_ns: 2_002,
            bids: locked.bids,
            asks: Vec::new(),
        };
        assert!(empty_asks.validate_not_crossed().is_ok());
        assert_eq!(empty_asks.spread(), None);
        assert_eq!(empty_asks.mid(), None);
    }

    #[test]
    fn bar_validates_ohlc_timestamps_and_volume_and_market_event_roundtrips_json() {
        let id: InstrumentId = "NSE:RELIANCE".parse().unwrap();
        let valid_bar = Bar {
            instrument: id.clone(),
            open_ts_ns: 1_000,
            close_ts_ns: 2_000,
            open: Price::try_new(dec!(2500.00)).unwrap(),
            high: Price::try_new(dec!(2525.50)).unwrap(),
            low: Price::try_new(dec!(2490.25)).unwrap(),
            close: Price::try_new(dec!(2510.00)).unwrap(),
            volume: dec!(12500),
        };
        assert!(valid_bar.validate().is_ok());

        let mut bad_ts = valid_bar.clone();
        bad_ts.close_ts_ns = 999;
        assert_eq!(
            bad_ts.validate(),
            Err(TypesError::InvalidBarTimestamps {
                open_ts_ns: 1_000,
                close_ts_ns: 999,
            })
        );

        let mut bad_ohlc = valid_bar.clone();
        bad_ohlc.high = Price::try_new(dec!(2505.00)).unwrap(); // < close (2510)
        assert!(matches!(
            bad_ohlc.validate(),
            Err(TypesError::InvalidBarOhlc { .. })
        ));

        let mut bad_vol = valid_bar.clone();
        bad_vol.volume = dec!(-1);
        assert_eq!(
            bad_vol.validate(),
            Err(TypesError::NegativeVolume(dec!(-1)))
        );

        let evt = MarketEvent::Bar(valid_bar);
        assert_eq!(evt.instrument(), &id);
        assert_eq!(evt.ts_ns(), 2_000);
        let json = serde_json::to_string(&evt).unwrap();
        let decoded: MarketEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, evt);
    }

    #[test]
    fn orderbook_ignores_zero_qty_tombstone_levels() {
        let book = OrderBookL2 {
            instrument: "BINANCE:BTCUSDT".parse().unwrap(),
            ts_ns: 1,
            bids: vec![
                BookLevel {
                    price: Price::try_new(dec!(105)).unwrap(),
                    qty: Qty::new(dec!(0)),
                },
                BookLevel {
                    price: Price::try_new(dec!(100)).unwrap(),
                    qty: Qty::new(dec!(2)),
                },
            ],
            asks: vec![
                BookLevel {
                    price: Price::try_new(dec!(99)).unwrap(),
                    qty: Qty::new(dec!(0)),
                },
                BookLevel {
                    price: Price::try_new(dec!(101)).unwrap(),
                    qty: Qty::new(dec!(3)),
                },
            ],
        };
        assert_eq!(book.best_bid().map(|p| p.as_decimal()), Some(dec!(100)));
        assert_eq!(book.best_ask().map(|p| p.as_decimal()), Some(dec!(101)));
        assert!(book.validate_not_crossed().is_ok());
    }
}
