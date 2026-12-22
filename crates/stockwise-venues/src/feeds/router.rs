//! Automatic keyless feed router across Binance, Coinbase, and Yahoo Finance.

use crate::feeds::yahoo::{EXCHANGE_SUFFIXES, exchange_suffix};
use crate::feeds::{BinanceFeed, CoinbaseFeed, YahooFeed, binance, coinbase};
use crate::traits::{MarketFeed, VenueError};
use async_trait::async_trait;
use rust_decimal::Decimal;
use stockwise_types::{Bar, InstrumentId, OrderBookL2, Position, Price, Qty, Side, Tick};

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

/// Whether the engine can name the currency `instrument` is quoted in: US and Indian
/// listings and crypto pairs. Other exchanges would be booked in the configured currency.
#[must_use]
pub fn quote_currency_known(instrument: &InstrumentId) -> bool {
    let indian = |suffix: &str| matches!(suffix, "NS" | "BO");
    let venue_known = match exchange_suffix(instrument.venue()) {
        None => true,
        // `NSE_EQ:` and `BSE_EQ:` are not read as Indian by `infer_currency`.
        Some(suffix) => indian(suffix) && instrument.is_indian_market(),
    };
    // US share classes are one letter (`BRK.B`), so any longer tail is another exchange.
    let foreign_ticker = instrument
        .symbol()
        .rsplit_once('.')
        .is_some_and(|(_, tail)| {
            !indian(tail)
                && (tail.len() > 1 || EXCHANGE_SUFFIXES.iter().any(|(_, suffix)| *suffix == tail))
        })
        // Yahoo currencies and futures: `EURUSD=X`, `GC=F`.
        || instrument.symbol().contains('=');
    venue_known
        && !foreign_ticker
        && (instrument.is_indian_market() || pair_quote_known(instrument))
}

/// `infer_currency` books every Binance pair in USDT and other crypto pairs in USD or USDT,
/// so a pair quoted in anything else (`COINBASE:BTC-GBP`, `ETH-BTC`) is not known.
fn pair_quote_known(instrument: &InstrumentId) -> bool {
    match instrument.venue() {
        "BINANCE" => binance::normalize_symbol(instrument).ends_with("USDT"),
        "COINBASE" => {
            let product = coinbase::normalize_product_id(instrument);
            product.ends_with("-USD") || product.ends_with("-USDT")
        }
        // Shorter tails are US share classes: `BRK-B`, `BAC-PL`.
        _ => instrument
            .symbol()
            .rsplit_once(['-', '/'])
            .is_none_or(|(_, quote)| quote.len() < 3 || matches!(quote, "USD" | "USDT")),
    }
}

/// Refuse to book an order whose quote currency is unknown, unless it only reduces a
/// position already held, so that it can still be closed.
pub fn ensure_bookable(
    instrument: &InstrumentId,
    side: Side,
    qty: Qty,
    positions: &[Position],
) -> Result<(), VenueError> {
    ensure_supported(instrument)?;
    let held = positions
        .iter()
        .find(|p| p.instrument == *instrument)
        .map_or(Decimal::ZERO, Position::net_qty);
    let closable = match side {
        Side::Buy => -held,
        Side::Sell => held,
    };
    if quote_currency_known(instrument) || qty.as_decimal() <= closable {
        return Ok(());
    }
    Err(VenueError::Unsupported(format!(
        "quote currency of `{instrument}` is not known, so it cannot be booked; orders work for US, NSE and BSE listings and for crypto pairs in USD or USDT (an existing position can still be closed)"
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

    async fn fetch_book(
        &self,
        instrument: &InstrumentId,
        depth: usize,
    ) -> Result<OrderBookL2, VenueError> {
        self.select(instrument)?.fetch_book(instrument, depth).await
    }
}
