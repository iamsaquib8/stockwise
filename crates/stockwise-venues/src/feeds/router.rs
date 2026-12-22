//! Automatic keyless feed router across Binance, Coinbase, and Yahoo Finance.

use crate::feeds::yahoo::exchange_suffix;
use crate::feeds::{BinanceFeed, CoinbaseFeed, YahooFeed};
use crate::traits::{MarketFeed, VenueError};
use async_trait::async_trait;
use stockwise_types::{Bar, InstrumentId, OrderBookL2, Tick};

/// Determine the keyless venue responsible for `instrument`:
/// - `BINANCE:*` -> `"binance"`
/// - `COINBASE:*` -> `"coinbase"`
/// - Crypto pairs ending in `USDT` -> `"binance"`
/// - Crypto pairs ending in `-USD` -> `"coinbase"`
/// - Exchange prefixes with a Yahoo suffix (`LON:`, `NSE:`, ...) -> `"yahoo"`
/// - All other symbols (US & Indian equities, ETFs, indices) -> `"yahoo"`
#[must_use]
pub fn route_venue(instrument: &InstrumentId) -> &'static str {
    match instrument.venue() {
        "BINANCE" => return "binance",
        "COINBASE" => return "coinbase",
        venue if exchange_suffix(venue).is_some() => return "yahoo",
        _ => {}
    }
    let sym = instrument.symbol();
    if sym.ends_with("USDT") {
        return "binance";
    }
    if sym.ends_with("-USD") {
        return "coinbase";
    }
    "yahoo"
}

/// Prefixes that leave the symbol as typed: US exchanges and broker venue names.
const PLAIN_VENUES: &[&str] = &[
    "AUTO", "YAHOO", "BINANCE", "COINBASE", "NASDAQ", "NYSE", "AMEX", "ARCA", "NYSEARCA", "BATS",
    "ALPACA", "IBKR", "ZERODHA", "ANGEL", "UPSTOX", "DHAN", "FYERS",
];

/// Refuse a `VENUE:` prefix the keyless feeds do not know, rather than ignore it and
/// quote a different market.
pub fn ensure_supported(instrument: &InstrumentId) -> Result<(), VenueError> {
    let venue = instrument.venue();
    if PLAIN_VENUES.contains(&venue) || exchange_suffix(venue).is_some() {
        return Ok(());
    }
    Err(VenueError::Unsupported(format!(
        "unknown exchange prefix `{venue}:`; use a supported one (NSE, BSE, NASDAQ, NYSE, LON, XETRA, TSX, ASX, HKEX, BINANCE, COINBASE) or drop it and type the Yahoo ticker, such as VOD.L"
    )))
}

/// Composite keyless [`MarketFeed`] dispatching requests via [`route_venue`].
#[derive(Debug, Clone)]
pub struct KeylessRouter {
    binance: BinanceFeed,
    coinbase: CoinbaseFeed,
    yahoo: YahooFeed,
}

impl KeylessRouter {
    /// Construct a router wired to default public Binance, Coinbase, and Yahoo endpoints.
    pub fn new() -> Result<Self, VenueError> {
        Ok(Self {
            binance: BinanceFeed::new()?,
            coinbase: CoinbaseFeed::new()?,
            yahoo: YahooFeed::new()?,
        })
    }

    /// Construct a router from explicitly configured feeds (useful for offline tests).
    #[must_use]
    pub const fn from_feeds(
        binance: BinanceFeed,
        coinbase: CoinbaseFeed,
        yahoo: YahooFeed,
    ) -> Self {
        Self {
            binance,
            coinbase,
            yahoo,
        }
    }

    fn select(&self, instrument: &InstrumentId) -> Result<&dyn MarketFeed, VenueError> {
        ensure_supported(instrument)?;
        Ok(match route_venue(instrument) {
            "binance" => &self.binance,
            "coinbase" => &self.coinbase,
            _ => &self.yahoo,
        })
    }
}

#[async_trait]
impl MarketFeed for KeylessRouter {
    fn id(&self) -> &str {
        "keyless_quotes"
    }

    async fn fetch_quote(&self, instrument: &InstrumentId) -> Result<Tick, VenueError> {
        self.select(instrument)?.fetch_quote(instrument).await
    }

    async fn fetch_bars(
        &self,
        instrument: &InstrumentId,
        resolution: &str,
        limit: usize,
    ) -> Result<Vec<Bar>, VenueError> {
        self.select(instrument)?
            .fetch_bars(instrument, resolution, limit)
            .await
    }

    async fn fetch_book(
        &self,
        instrument: &InstrumentId,
        depth: usize,
    ) -> Result<OrderBookL2, VenueError> {
        self.select(instrument)?.fetch_book(instrument, depth).await
    }
}
