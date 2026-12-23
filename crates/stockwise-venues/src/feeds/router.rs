//! Automatic keyless feed router across Binance, Coinbase, and Yahoo Finance.

use crate::feeds::yahoo::exchange_suffix;
use crate::feeds::{BinanceFeed, CoinbaseFeed, YahooFeed};
use crate::traits::{MarketFeed, VenueError};
use async_trait::async_trait;
use stockwise_types::{Bar, Dividend, InstrumentId, OrderBookL2, Position, Price, Qty, Side, Tick};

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

/// Whether the engine knows the currency `instrument` is quoted in, so that it can be booked.
/// See [`InstrumentId::quote_currency`].
#[must_use]
pub fn quote_currency_known(instrument: &InstrumentId) -> bool {
    ensure_supported(instrument).is_ok() && instrument.quote_currency().is_ok()
}

/// Refuse to book an order whose quote currency is unknown or differs from the one the
/// position is held in, unless it only reduces that position, so it can still be closed.
pub fn ensure_bookable(
    instrument: &InstrumentId,
    side: Side,
    qty: Qty,
    positions: &[Position],
) -> Result<(), VenueError> {
    ensure_supported(instrument)?;
    let held = positions
        .iter()
        .find(|p| p.instrument == *instrument && !p.net_qty().is_zero());
    if held.is_some_and(|p| qty.as_decimal() <= p.closable_qty(side)) {
        return Ok(());
    }
    match (instrument.quote_currency(), held) {
        (Err(reason), _) => Err(VenueError::Unsupported(format!(
            "quote currency of `{instrument}` is not known, so it cannot be booked: {reason} (an existing position can still be closed)"
        ))),
        (Ok(quoted), Some(p)) if p.currency != quoted => Err(VenueError::Unsupported(format!(
            "`{instrument}` is held in {} but its quote currency is {quoted}; close that position before adding to it",
            p.currency
        ))),
        _ => Ok(()),
    }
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

    async fn fetch_quote_with_prev_close(
        &self,
        instrument: &InstrumentId,
    ) -> Result<(Tick, Option<Price>), VenueError> {
        self.select(instrument)?
            .fetch_quote_with_prev_close(instrument)
            .await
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

    async fn fetch_bars_between(
        &self,
        instrument: &InstrumentId,
        resolution: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<Vec<Bar>, VenueError> {
        self.select(instrument)?
            .fetch_bars_between(instrument, resolution, from_ns, to_ns)
            .await
    }

    fn has_dividends(&self, instrument: &InstrumentId) -> bool {
        self.select(instrument)
            .is_ok_and(|feed| feed.has_dividends(instrument))
    }

    async fn fetch_history_between(
        &self,
        instrument: &InstrumentId,
        resolution: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<(Vec<Bar>, Vec<Dividend>), VenueError> {
        self.select(instrument)?
            .fetch_history_between(instrument, resolution, from_ns, to_ns)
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

#[cfg(test)]
mod tests {
    use crate::feeds::yahoo;

    #[test]
    fn feed_and_currency_tables_list_the_same_exchanges() {
        for (prefix, suffix) in yahoo::EXCHANGE_SUFFIXES {
            assert_eq!(stockwise_types::exchange_suffix(prefix), Some(*suffix));
        }
    }
}
