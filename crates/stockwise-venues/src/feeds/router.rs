//! Automatic keyless feed router across Binance, Coinbase, and Yahoo Finance.

use crate::backup::Backup;
use crate::broker_quotes::{BrokerQuotes, Quoted, STALE_QUOTE_NS, is_stale_quote};
use crate::brokers::openalgo;
use crate::feeds::listing::{self, Listing};
use crate::feeds::{BinanceFeed, CoinbaseFeed, SearchMatch, YahooFeed, massive};
use crate::http::now_ts_ns;
use crate::traits::{History, MarketFeed, OddBar, VenueError};
use async_trait::async_trait;
use std::sync::Arc;
use stockwise_types::{
    Bar, Dividend, InstrumentId, OrderBookL2, Position, Price, Qty, Side, Tick, exchange_suffix,
};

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

/// The name of a venue from [`route_venue`] for a reader.
#[must_use]
pub fn venue_label(venue: &str) -> &str {
    match venue {
        "binance" => "Binance",
        "coinbase" => "Coinbase",
        "yahoo" => "Yahoo Finance",
        massive::ID => "Massive",
        openalgo::ID => openalgo::NAME,
        other => other,
    }
}

/// Prefixes that leave the symbol as typed: US exchanges and broker venue names.
const PLAIN_VENUES: &[&str] = &[
    "AUTO", "YAHOO", "BINANCE", "COINBASE", "NASDAQ", "NYSE", "AMEX", "ARCA", "NYSEARCA", "BATS",
    "ALPACA", "IBKR", "ZERODHA", "ANGEL", "UPSTOX", "DHAN", "FYERS",
];

/// Where a coin pair can be quoted. Each of them counts as a market of its own.
const COIN_VENUES: &[&str] = &["AUTO", "YAHOO", "BINANCE", "COINBASE"];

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

/// Refuse to book an order whose exchange or quote currency is unknown, or whose currency differs
/// from the one the position is held in, unless it only reduces that position, so it can still be closed.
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
    let venue = instrument.venue();
    if instrument.is_crypto_pair() && !COIN_VENUES.contains(&venue) {
        let symbol = instrument.symbol();
        let instead = if symbol.contains('-') {
            format!("{symbol}, COINBASE:{symbol}")
        } else {
            format!("BINANCE:{symbol}")
        };
        return Err(VenueError::Unsupported(format!(
            "`{instrument}` is a coin pair, and {venue} is a stock exchange or broker here; write {instead} (an existing position can still be closed)"
        )));
    }
    if instrument.exchange_unstated() {
        return Err(VenueError::Unsupported(format!(
            "`{instrument}` does not say which exchange the share is on, so it could count apart from the same share under another name; write the ticker alone, such as AAPL for a US share, INFY.NS for NSE or INFY.BO for BSE (an existing position can still be closed)"
        )));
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
    backup: Option<Arc<Backup>>,
    broker: Option<Arc<BrokerQuotes>>,
    broker_fallback: Option<Arc<BrokerQuotes>>,
}

impl KeylessRouter {
    /// Construct a router wired to default public Binance, Coinbase, and Yahoo endpoints.
    pub fn new() -> Result<Self, VenueError> {
        Ok(Self {
            binance: BinanceFeed::new()?,
            coinbase: CoinbaseFeed::new()?,
            yahoo: YahooFeed::new()?,
            backup: None,
            broker: None,
            broker_fallback: None,
        })
    }

    /// Let `backup` give a series of daily prices when Yahoo fails. Only for commands that read: they
    /// have to say so.
    #[must_use]
    pub fn with_backup(mut self, backup: Backup) -> Self {
        self.backup = Some(Arc::new(backup));
        self
    }

    /// Ask `broker` first in [`MarketFeed::fetch_quote_and_source`] and [`MarketFeed::fetch_book`]
    /// (for NSE and BSE shares). Nothing else asks it.
    #[must_use]
    pub fn with_broker(mut self, broker: Arc<BrokerQuotes>) -> Self {
        self.broker = Some(broker);
        self
    }

    /// Ask `broker` as a fallback when Yahoo fails or returns a stale `.NS`/`.BO` quote
    /// (such as for Indian REITs and InvITs).
    #[must_use]
    pub fn with_broker_fallback(mut self, broker: Arc<BrokerQuotes>) -> Self {
        self.broker_fallback = Some(broker);
        self
    }

    /// Fetch a quote from the keyless source, falling back to `broker` when `instrument` is
    /// served by the broker and Yahoo fails or its quote is older than `max_age_ns` relative to
    /// `now_ns`.
    pub async fn fetch_quote_with_stale_fallback(
        &self,
        instrument: &InstrumentId,
        broker: Option<&BrokerQuotes>,
        now_ns: i64,
        max_age_ns: i64,
    ) -> Result<Quoted, VenueError> {
        let source = route_venue(instrument);
        let fallback_ok = source == "yahoo" && broker.is_some_and(|b| b.serves(instrument));
        match self.fetch_quote_with_prev_close(instrument).await {
            Ok((tick, prev)) => {
                if fallback_ok
                    && is_stale_quote(&tick, now_ns, max_age_ns)
                    && let Some(b) = broker
                    && let Ok((btick, bprev)) = b.quote(instrument).await
                {
                    return Ok(Quoted {
                        tick: btick,
                        prev: bprev,
                        source: openalgo::ID.into(),
                        note: Some(format!(
                            "{} quote was stale; using {}",
                            venue_label(source),
                            openalgo::NAME
                        )),
                    });
                }
                Ok(Quoted {
                    tick,
                    prev,
                    source: source.into(),
                    note: None,
                })
            }
            Err(err) => {
                if fallback_ok
                    && let Some(b) = broker
                    && let Ok((btick, bprev)) = b.quote(instrument).await
                {
                    return Ok(Quoted {
                        tick: btick,
                        prev: bprev,
                        source: openalgo::ID.into(),
                        note: Some(format!(
                            "{} quote failed; using {}",
                            venue_label(source),
                            openalgo::NAME
                        )),
                    });
                }
                Err(err)
            }
        }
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
            backup: None,
            broker: None,
            broker_fallback: None,
        }
    }

    /// Trading hours of a share, fund or index, from Yahoo.
    pub async fn fetch_listing(&self, instrument: &InstrumentId) -> Result<Listing, VenueError> {
        ensure_supported(instrument)?;
        listing::fetch(self.yahoo.base_url(), instrument).await
    }

    /// Search Yahoo Finance for listed instruments matching `query`.
    pub async fn search_symbols(&self, query: &str) -> Result<Vec<SearchMatch>, VenueError> {
        self.yahoo.search_matches(query).await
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

    async fn fetch_quote_and_source(
        &self,
        instrument: &InstrumentId,
    ) -> Result<Quoted, VenueError> {
        let broker = self.broker.as_ref().filter(|b| b.serves(instrument));
        let why = match broker {
            Some(broker) => match broker.quote(instrument).await {
                Ok((tick, prev)) => {
                    return Ok(Quoted {
                        tick,
                        prev,
                        source: openalgo::ID.into(),
                        note: None,
                    });
                }
                Err(why) => why,
            },
            None => None,
        };
        if let Some(fallback) = self.broker_fallback.as_deref() {
            return self
                .fetch_quote_with_stale_fallback(
                    instrument,
                    Some(fallback),
                    now_ts_ns(),
                    STALE_QUOTE_NS,
                )
                .await;
        }
        let (tick, prev) = self.fetch_quote_with_prev_close(instrument).await?;
        let source = route_venue(instrument);
        Ok(Quoted {
            tick,
            prev,
            source: source.into(),
            note: why.map(|why| format!("{why}. This price is from {}", venue_label(source))),
        })
    }

    fn broker(&self) -> Option<&BrokerQuotes> {
        self.broker.as_deref()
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

    async fn fetch_bars_and_odd(
        &self,
        instrument: &InstrumentId,
        resolution: &str,
        limit: usize,
    ) -> Result<(Vec<Bar>, Vec<OddBar>), VenueError> {
        self.select(instrument)?
            .fetch_bars_and_odd(instrument, resolution, limit)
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

    fn backup(&self) -> Option<&Backup> {
        self.backup.as_deref()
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

    async fn fetch_history(
        &self,
        instrument: &InstrumentId,
        resolution: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<History, VenueError> {
        self.select(instrument)?
            .fetch_history(instrument, resolution, from_ns, to_ns)
            .await
    }

    async fn fetch_book(
        &self,
        instrument: &InstrumentId,
        depth: usize,
    ) -> Result<OrderBookL2, VenueError> {
        ensure_supported(instrument)?;
        if let Some(broker) = self.broker.as_ref().filter(|b| b.serves(instrument)) {
            return broker.book(instrument, depth).await;
        }
        self.select(instrument)?.fetch_book(instrument, depth).await
    }
}
