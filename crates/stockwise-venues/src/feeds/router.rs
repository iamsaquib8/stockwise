//! Automatic keyless feed router across Binance, Coinbase, and Yahoo Finance.

use crate::backup::Backup;
use crate::broker_quotes::{BrokerQuotes, Quoted, STALE_QUOTE_NS, is_stale_quote};
use crate::brokers::openalgo;
#[cfg(feature = "personal")]
use crate::feeds::amfi::{self, AmfiFeed};
use crate::feeds::listing::{self, Listing};
use crate::feeds::{BinanceFeed, CoinbaseFeed, SearchMatch, YahooFeed, massive};
use crate::http::now_ts_ns;
use crate::traits::{History, MarketFeed, OddBar, VenueError};
use async_trait::async_trait;
use std::sync::Arc;
#[cfg(feature = "personal")]
use std::time::Duration;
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
        #[cfg(feature = "personal")]
        amfi::AMFI_VENUE => return amfi::AMFI_ID,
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
        #[cfg(feature = "personal")]
        amfi::AMFI_ID => "AMFI",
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
    #[cfg(feature = "personal")]
    if venue == amfi::AMFI_VENUE {
        return Ok(());
    }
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
    #[cfg(feature = "personal")]
    if instrument.is_amfi_fund() {
        return Err(VenueError::Unsupported(format!(
            "`{instrument}` is an AMFI mutual fund (daily NAV only) and cannot be traded via `order` or `run`"
        )));
    }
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
    #[cfg(feature = "personal")]
    amfi: Option<AmfiFeed>,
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
            #[cfg(feature = "personal")]
            amfi: Some(AmfiFeed::new()?),
            backup: None,
            broker: None,
            broker_fallback: None,
        })
    }

    /// Attach an explicit [`AmfiFeed`] (useful for offline tests).
    #[cfg(feature = "personal")]
    #[must_use]
    pub fn with_amfi(mut self, amfi: AmfiFeed) -> Self {
        self.amfi = Some(amfi);
        self
    }

    /// Return the configured [`AmfiFeed`], if present.
    #[cfg(feature = "personal")]
    #[must_use]
    pub const fn amfi(&self) -> Option<&AmfiFeed> {
        self.amfi.as_ref()
    }

    /// Let `backup` give a series of daily prices when Yahoo fails. Only for commands that read: they
    /// have to say so.
    #[must_use]
    pub fn with_backup(mut self, backup: Backup) -> Self {
        self.backup = Some(Arc::new(backup));
        self
    }

    /// Ask `broker` first in [`MarketFeed::fetch_quote_and_source`]. Nothing else asks it.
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
            #[cfg(feature = "personal")]
            amfi: None,
            backup: None,
            broker: None,
            broker_fallback: None,
        }
    }

    /// Trading hours of a share, fund or index, from Yahoo.
    pub async fn fetch_listing(&self, instrument: &InstrumentId) -> Result<Listing, VenueError> {
        ensure_supported(instrument)?;
        #[cfg(feature = "personal")]
        if instrument.is_amfi_fund() {
            return Err(VenueError::Unsupported(format!(
                "`{instrument}` is an AMFI mutual fund (daily NAV only); exchange trading hours are not supported"
            )));
        }
        listing::fetch(self.yahoo.base_url(), instrument).await
    }

    /// Search Yahoo Finance for listed instruments matching `query`.
    ///
    /// When built with `--features personal`, also searches AMFI Direct Growth/IDCW schemes
    /// concurrently and merges them so AMFI hits are visible alongside Yahoo hits.
    pub async fn search_symbols(&self, query: &str) -> Result<Vec<SearchMatch>, VenueError> {
        let (matches, warning) = self.search_symbols_with_note(query).await?;
        if let Some(warning) = warning {
            eprintln!("warning: {warning}");
        }
        Ok(matches)
    }

    /// Search Yahoo Finance (and AMFI when `personal` is enabled), returning any non-fatal
    /// warning when one feed failed but the other still returned a usable answer.
    pub async fn search_symbols_with_note(
        &self,
        query: &str,
    ) -> Result<(Vec<SearchMatch>, Option<String>), VenueError> {
        #[cfg(feature = "personal")]
        if let Some(amfi) = &self.amfi {
            let amfi_timeout = if amfi.has_cached_catalog().await {
                AMFI_SEARCH_TIMEOUT
            } else {
                AMFI_COLD_SEARCH_TIMEOUT
            };
            let (yahoo_res, amfi_res) = tokio::join!(
                tokio::time::timeout(YAHOO_SEARCH_TIMEOUT, self.yahoo.search_matches(query)),
                tokio::time::timeout(amfi_timeout, amfi.search_matches(query)),
            );
            let yahoo_res = yahoo_res.unwrap_or_else(|_| {
                Err(VenueError::Timeout("Yahoo Finance search timed out".into()))
            });
            let (mf_hits, amfi_note) = match amfi_res {
                Ok(Ok(hits)) => (hits, None),
                Ok(Err(err)) => (
                    Vec::new(),
                    Some(format!(
                        "AMFI mutual fund search failed ({err}); showing Yahoo Finance results only."
                    )),
                ),
                Err(_) => (
                    Vec::new(),
                    Some(
                        "AMFI mutual fund search timed out; showing Yahoo Finance results only."
                            .to_string(),
                    ),
                ),
            };
            let prefer_amfi = search_prefers_amfi(query);
            return match yahoo_res {
                Ok(yahoo_hits) => {
                    let note = if yahoo_hits.is_empty() || prefer_amfi {
                        amfi_note
                    } else {
                        None
                    };
                    let combined = merge_search_matches(yahoo_hits, mf_hits, prefer_amfi);
                    Ok((combined, note))
                }
                Err(yahoo_err) if !mf_hits.is_empty() => {
                    let note = match &yahoo_err {
                        VenueError::Disconnected(_) | VenueError::Timeout(_) => format!(
                            "Yahoo Finance search failed (no connection: {yahoo_err}); showing AMFI mutual fund matches only."
                        ),
                        _ => format!(
                            "Yahoo Finance search failed ({yahoo_err}); showing AMFI mutual fund matches only."
                        ),
                    };
                    Ok((mf_hits, Some(note)))
                }
                Err(yahoo_err) => Err(yahoo_err),
            };
        }
        self.yahoo.search_matches(query).await.map(|m| (m, None))
    }

    fn select(&self, instrument: &InstrumentId) -> Result<&dyn MarketFeed, VenueError> {
        ensure_supported(instrument)?;
        Ok(match route_venue(instrument) {
            "binance" => &self.binance,
            "coinbase" => &self.coinbase,
            #[cfg(feature = "personal")]
            amfi::AMFI_ID => self.amfi.as_ref().ok_or_else(|| {
                VenueError::Unsupported(format!("AMFI feed is not configured for `{instrument}`"))
            })?,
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
        self.select(instrument)?.fetch_book(instrument, depth).await
    }
}

/// Time budgets for concurrent search branches so neither stalls past MCP's 4s limit.
#[cfg(feature = "personal")]
const YAHOO_SEARCH_TIMEOUT: Duration = Duration::from_millis(2_500);
#[cfg(feature = "personal")]
const AMFI_SEARCH_TIMEOUT: Duration = Duration::from_millis(2_500);
/// Longer wait when the AMFI cache is cold so short-lived CLI commands can finish the initial download.
#[cfg(feature = "personal")]
const AMFI_COLD_SEARCH_TIMEOUT: Duration = Duration::from_secs(20);

/// Whether `query` looks targeted at an AMFI mutual fund scheme rather than a listed equity.
#[cfg(feature = "personal")]
fn search_prefers_amfi(query: &str) -> bool {
    let trimmed = query.trim();
    if amfi::parse_amfi_symbol(trimmed).is_some() || amfi::is_valid_scheme_code(trimmed) {
        return true;
    }
    let upper = trimmed.to_ascii_uppercase();
    if upper.len() == 12
        && upper.starts_with("INF")
        && upper.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    [
        "mutual fund",
        "direct plan",
        "direct growth",
        "idcw",
        "elss",
        "index fund",
        " nav",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

/// Merge Yahoo and AMFI search matches so AMFI hits are not starved by a 5-hit MCP cap.
#[cfg(feature = "personal")]
fn merge_search_matches(
    yahoo: Vec<SearchMatch>,
    amfi: Vec<SearchMatch>,
    prefer_amfi: bool,
) -> Vec<SearchMatch> {
    if amfi.is_empty() {
        return yahoo;
    }
    if yahoo.is_empty() {
        return amfi;
    }
    if prefer_amfi {
        let mut out = amfi;
        out.extend(yahoo);
        return out;
    }
    let mut out = Vec::with_capacity(yahoo.len() + amfi.len());
    let mut y_iter = yahoo.into_iter();
    let mut m_iter = amfi.into_iter();
    loop {
        match (y_iter.next(), m_iter.next()) {
            (Some(y), Some(m)) => {
                out.push(y);
                out.push(m);
            }
            (Some(y), None) => {
                out.push(y);
                out.extend(y_iter);
                break;
            }
            (None, Some(m)) => {
                out.push(m);
                out.extend(m_iter);
                break;
            }
            (None, None) => break,
        }
    }
    out
}

#[cfg(all(test, feature = "personal"))]
mod amfi_router_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const SAMPLE_NAV: &str = "\
Scheme Code;ISIN Div Payout/ ISIN Growth;ISIN Div Reinvestment;Scheme Name;Net Asset Value;Date\r\n\
120503;INF846K01EW2;-;Axis ELSS Tax Saver Fund - Direct Plan - Growth;105.4321;31-Dec-2026\r\n\
120502;INF846K01EX0;-;Axis ELSS Tax Saver Fund - Direct Plan - IDCW;32.1500;31-Dec-2026\r\n";

    async fn mock_server(status: &'static str, body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0_u8; 1024];
                let _ = socket.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn interleaves_amfi_hits_even_when_yahoo_returns_five_or_more() {
        let yahoo_body = r#"{"quotes":[
            {"symbol":"AXISBANK.NS","shortname":"Axis Bank","quoteType":"EQUITY"},
            {"symbol":"AXISBANK.BO","shortname":"Axis Bank BSE","quoteType":"EQUITY"},
            {"symbol":"AXISCETF.NS","shortname":"Axis ETF","quoteType":"ETF"},
            {"symbol":"AXISGOLD.NS","shortname":"Axis Gold","quoteType":"ETF"},
            {"symbol":"AXISNIFTY.NS","shortname":"Axis Nifty","quoteType":"ETF"},
            {"symbol":"AXISTECH.NS","shortname":"Axis Tech","quoteType":"ETF"}
        ]}"#;
        let yahoo_url = mock_server("200 OK", yahoo_body).await;
        let amfi_url = mock_server("200 OK", SAMPLE_NAV).await;
        let router = KeylessRouter::from_feeds(
            BinanceFeed::with_base_url(&yahoo_url).unwrap(),
            CoinbaseFeed::with_base_url(&yahoo_url).unwrap(),
            YahooFeed::with_base_url(&yahoo_url).unwrap(),
        )
        .with_amfi(AmfiFeed::with_url(format!("{amfi_url}/NAVAll.txt")).unwrap());

        let (hits, note) = router.search_symbols_with_note("axis").await.unwrap();
        assert!(note.is_none());
        let top5: Vec<&str> = hits.iter().take(5).map(|h| h.symbol.as_str()).collect();
        assert!(
            top5.contains(&"AMFI:120503"),
            "AMFI hit must appear in top 5: {top5:?}"
        );
        assert_eq!(
            top5,
            [
                "AXISBANK.NS",
                "AMFI:120503",
                "AXISBANK.BO",
                "AMFI:120502",
                "AXISCETF.NS"
            ]
        );

        let (code_hits, _) = router
            .search_symbols_with_note("AMFI:120503")
            .await
            .unwrap();
        assert_eq!(code_hits[0].symbol, "AMFI:120503");
    }

    #[tokio::test]
    async fn yahoo_error_is_reported_when_amfi_returns_hits_and_propagated_when_empty() {
        let yahoo_url = mock_server("500 Internal Server Error", "{}").await;
        let amfi_url = mock_server("200 OK", SAMPLE_NAV).await;
        let router = KeylessRouter::from_feeds(
            BinanceFeed::with_base_url(&yahoo_url).unwrap(),
            CoinbaseFeed::with_base_url(&yahoo_url).unwrap(),
            YahooFeed::with_base_url(&yahoo_url).unwrap(),
        )
        .with_amfi(AmfiFeed::with_url(format!("{amfi_url}/NAVAll.txt")).unwrap());

        let (hits, note) = router.search_symbols_with_note("axis elss").await.unwrap();
        assert_eq!(hits[0].symbol, "AMFI:120503");
        let note = note.expect("Yahoo error must be surfaced in note");
        assert!(note.contains("Yahoo Finance search failed"), "{note}");

        let err = router
            .search_symbols_with_note("nonexistent-co-xyz")
            .await
            .unwrap_err();
        assert!(matches!(err, VenueError::Http(_)), "{err}");
    }

    #[tokio::test]
    async fn amfi_error_is_surfaced_when_yahoo_returns_empty_and_listing_short_circuits() {
        let yahoo_url = mock_server("200 OK", r#"{"quotes":[]}"#).await;
        let amfi_url = mock_server("500 Internal Server Error", "").await;
        let router = KeylessRouter::from_feeds(
            BinanceFeed::with_base_url(&yahoo_url).unwrap(),
            CoinbaseFeed::with_base_url(&yahoo_url).unwrap(),
            YahooFeed::with_base_url(&yahoo_url).unwrap(),
        )
        .with_amfi(AmfiFeed::with_url(format!("{amfi_url}/NAVAll.txt")).unwrap());

        let (hits, note) = router.search_symbols_with_note("axis").await.unwrap();
        assert!(hits.is_empty());
        let note = note.expect("AMFI failure must be surfaced when Yahoo returns empty");
        assert!(note.contains("AMFI mutual fund search failed"), "{note}");

        let id: InstrumentId = "AMFI:120503".parse().unwrap();
        let err = router.fetch_listing(&id).await.unwrap_err();
        assert!(matches!(err, VenueError::Unsupported(_)), "{err}");
    }
}
