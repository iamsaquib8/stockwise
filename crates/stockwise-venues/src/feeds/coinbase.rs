//! Coinbase Exchange public spot market-data feed (keyless REST endpoints).

use crate::http::{
    DEFAULT_TIMEOUT_SECS, build_http_client, map_reqwest_error, now_ts_ns, parse_decimal_value,
    parse_price_str, parse_price_value, parse_qty_str, parse_qty_value, read_checked_body,
};
use crate::traits::{MarketFeed, VenueError, finished_in_range, get_paced};
use async_trait::async_trait;
use reqwest::Client;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use std::time::Duration;
use stockwise_types::{Bar, BookLevel, InstrumentId, OrderBookL2, Price, SessionState, Tick};

/// Default Coinbase Exchange public REST API base URL.
pub const DEFAULT_BASE_URL: &str = "https://api.exchange.coinbase.com";

/// Candles the venue returns per request, and the pause that keeps under its limit.
const PAGE: i64 = 300;
const PACE: Duration = Duration::from_millis(150);

/// The stats endpoint is often far slower than the ticker.
const STATS_TIMEOUT: Duration = Duration::from_secs(2);

/// Normalize an [`InstrumentId`] into a Coinbase product ID (e.g. `BTC-USD`, `ETHUSDT` -> `ETH-USDT`).
#[must_use]
pub fn normalize_product_id(instrument: &InstrumentId) -> String {
    let raw = instrument.symbol().to_ascii_uppercase().replace('/', "-");
    if raw.contains('-') {
        return raw;
    }
    for quote in ["USDT", "USDC", "USD", "EUR", "GBP", "BTC"] {
        if let Some(base) = raw.strip_suffix(quote)
            && !base.is_empty()
        {
            return format!("{base}-{quote}");
        }
    }
    raw
}

/// Map canonical StockWise bar resolution strings to Coinbase granularity in seconds.
pub fn map_granularity(resolution: &str) -> Result<u32, VenueError> {
    match resolution.trim().to_ascii_lowercase().as_str() {
        "1m" => Ok(60),
        "5m" => Ok(300),
        "15m" => Ok(900),
        "1h" => Ok(3600),
        "1d" => Ok(86400),
        other => Err(VenueError::Unsupported(format!(
            "coinbase granularity '{other}' not supported"
        ))),
    }
}

/// REST field names, with the WebSocket `ticker` names as aliases.
#[derive(Deserialize)]
struct TickerResponse {
    #[serde(alias = "best_bid")]
    bid: String,
    #[serde(alias = "best_ask")]
    ask: String,
    price: String,
    #[serde(alias = "last_size")]
    size: String,
}

#[derive(Deserialize)]
struct BookResponse {
    bids: Vec<Vec<Value>>,
    asks: Vec<Vec<Value>>,
}

/// Parse a Coinbase `/products/{id}/ticker` JSON response strictly using `Decimal` strings.
pub fn parse_quote_json(
    body: &str,
    instrument: &InstrumentId,
    ts_ns: i64,
) -> Result<Tick, VenueError> {
    let parsed: TickerResponse = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("coinbase ticker: {e}")))?;
    let tick = Tick {
        instrument: instrument.clone(),
        ts_ns,
        last: parse_price_str(&parsed.price, "price")?,
        size: parse_qty_str(&parsed.size, "size")?,
        bid: Some(parse_price_str(&parsed.bid, "bid")?),
        ask: Some(parse_price_str(&parsed.ask, "ask")?),
        session: SessionState::Regular,
    };
    tick.validate_l1()
        .map_err(|e| VenueError::Parse(format!("coinbase ticker invariant: {e}")))?;
    Ok(tick)
}

/// Price 24 hours ago (`open`) from a `/products/{id}/stats` response.
#[must_use]
pub fn parse_24h_open_json(body: &str) -> Option<Price> {
    let root: Value = serde_json::from_str(body).ok()?;
    parse_price_str(root.get("open")?.as_str()?, "open")
        .ok()
        .filter(|p| p.as_decimal() > Decimal::ZERO)
}

/// Parse a Coinbase `/products/{id}/candles` JSON array (`[time, low, high, open, close, volume]`),
/// sorting ascending by opening timestamp.
pub fn parse_bars_json(
    body: &str,
    instrument: &InstrumentId,
    granularity_secs: u32,
) -> Result<Vec<Bar>, VenueError> {
    let rows: Vec<Vec<Value>> = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("coinbase candles: {e}")))?;
    let span_ns = i64::from(granularity_secs).saturating_mul(1_000_000_000);
    let mut bars = Vec::with_capacity(rows.len());
    for (idx, row) in rows.iter().enumerate() {
        if row.len() < 6 {
            return Err(VenueError::Parse(format!(
                "coinbase candle row {idx} expected >= 6 fields, got {}",
                row.len()
            )));
        }
        let open_secs = row[0]
            .as_i64()
            .ok_or_else(|| VenueError::Parse(format!("coinbase candle[{idx}][0] time")))?;
        let open_ts_ns = open_secs.saturating_mul(1_000_000_000);
        let close_ts_ns = open_ts_ns.saturating_add(span_ns.saturating_sub(1).max(0));
        let low = parse_price_value(&row[1], "low")?;
        let high = parse_price_value(&row[2], "high")?;
        let open = parse_price_value(&row[3], "open")?;
        let close = parse_price_value(&row[4], "close")?;
        let volume = parse_decimal_value(&row[5], "volume")?;
        let bar = Bar {
            instrument: instrument.clone(),
            open_ts_ns,
            close_ts_ns,
            open,
            high,
            low,
            close,
            volume,
        };
        bar.validate()
            .map_err(|e| VenueError::Parse(format!("coinbase candle[{idx}] invariant: {e}")))?;
        bars.push(bar);
    }
    bars.sort_by_key(|b| b.open_ts_ns);
    Ok(bars)
}

/// Parse a Coinbase `/products/{id}/book?level=2` JSON response strictly using `Decimal`.
pub fn parse_book_json(
    body: &str,
    instrument: &InstrumentId,
    ts_ns: i64,
    depth: usize,
) -> Result<OrderBookL2, VenueError> {
    let parsed: BookResponse =
        serde_json::from_str(body).map_err(|e| VenueError::Parse(format!("coinbase book: {e}")))?;
    let bids = parse_levels(&parsed.bids, "bid", depth)?;
    let asks = parse_levels(&parsed.asks, "ask", depth)?;
    let book = OrderBookL2 {
        instrument: instrument.clone(),
        ts_ns,
        bids,
        asks,
    };
    book.validate_not_crossed()
        .map_err(|e| VenueError::Parse(format!("coinbase book invariant: {e}")))?;
    Ok(book)
}

fn parse_levels(
    raw: &[Vec<Value>],
    side: &str,
    depth: usize,
) -> Result<Vec<BookLevel>, VenueError> {
    let take = if depth == 0 {
        raw.len()
    } else {
        depth.min(raw.len())
    };
    let mut out = Vec::with_capacity(take);
    for (idx, row) in raw.iter().take(take).enumerate() {
        if row.len() < 2 {
            return Err(VenueError::Parse(format!(
                "coinbase book {side}[{idx}] expected >= 2 fields"
            )));
        }
        out.push(BookLevel {
            price: parse_price_value(&row[0], &format!("{side}.price"))?,
            qty: parse_qty_value(&row[1], &format!("{side}.qty"))?,
        });
    }
    Ok(out)
}

/// Keyless Coinbase Exchange spot market-data feed with injectable base URL for testing.
#[derive(Debug, Clone)]
pub struct CoinbaseFeed {
    base_url: String,
    client: Client,
}

impl CoinbaseFeed {
    /// Construct a Coinbase feed targeting [`DEFAULT_BASE_URL`].
    pub fn new() -> Result<Self, VenueError> {
        Self::with_base_url(DEFAULT_BASE_URL)
    }

    /// Construct a Coinbase feed targeting a custom base URL.
    pub fn with_base_url(base_url: impl Into<String>) -> Result<Self, VenueError> {
        let client = build_http_client(DEFAULT_TIMEOUT_SECS)?;
        Ok(Self::with_client(base_url, client))
    }

    /// Construct a Coinbase feed with an explicit HTTP client and base URL.
    #[must_use]
    pub fn with_client(base_url: impl Into<String>, client: Client) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            client,
        }
    }

    /// Configured REST base URL.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }
}

#[async_trait]
impl MarketFeed for CoinbaseFeed {
    fn id(&self) -> &str {
        "coinbase"
    }

    async fn fetch_quote(&self, instrument: &InstrumentId) -> Result<Tick, VenueError> {
        let product = normalize_product_id(instrument);
        let resp = self
            .client
            .get(format!("{}/products/{product}/ticker", self.base_url))
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let body = read_checked_body(self.id(), resp).await?;
        parse_quote_json(&body, instrument, now_ts_ns())
    }

    async fn fetch_quote_with_prev_close(
        &self,
        instrument: &InstrumentId,
    ) -> Result<(Tick, Option<Price>), VenueError> {
        let product = normalize_product_id(instrument);
        let stats = async {
            let resp = self
                .client
                .get(format!("{}/products/{product}/stats", self.base_url))
                .send()
                .await
                .ok()?;
            parse_24h_open_json(&read_checked_body(self.id(), resp).await.ok()?)
        };
        // A failed or slow stats call costs the change, not the quote.
        let (tick, open) = tokio::join!(
            self.fetch_quote(instrument),
            tokio::time::timeout(STATS_TIMEOUT, stats)
        );
        Ok((tick?, open.ok().flatten()))
    }

    async fn fetch_bars(
        &self,
        instrument: &InstrumentId,
        resolution: &str,
        limit: usize,
    ) -> Result<Vec<Bar>, VenueError> {
        let product = normalize_product_id(instrument);
        let granularity = map_granularity(resolution)?;
        let gran_str = granularity.to_string();
        let resp = self
            .client
            .get(format!("{}/products/{product}/candles", self.base_url))
            .query(&[("granularity", gran_str.as_str())])
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let body = read_checked_body(self.id(), resp).await?;
        let mut bars = parse_bars_json(&body, instrument, granularity)?;
        if limit > 0 && bars.len() > limit {
            let drop_count = bars.len() - limit;
            bars.drain(..drop_count);
        }
        Ok(bars)
    }

    async fn fetch_bars_between(
        &self,
        instrument: &InstrumentId,
        resolution: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<Vec<Bar>, VenueError> {
        let product = normalize_product_id(instrument);
        let granularity = map_granularity(resolution)?;
        let step = i64::from(granularity);
        let end = to_ns.min(now_ts_ns()).div_euclid(1_000_000_000);
        let mut start = from_ns.div_euclid(1_000_000_000).max(0);
        let mut bars = Vec::new();
        while start <= end {
            // Both ends are inclusive.
            let stop = start.saturating_add(PAGE * step - 1).min(end);
            let request = self
                .client
                .get(format!("{}/products/{product}/candles", self.base_url))
                .query(&[("granularity", step), ("start", start), ("end", stop)]);
            let body = get_paced(self.id(), request, PACE).await?;
            bars.extend(parse_bars_json(&body, instrument, granularity)?);
            start = stop + 1;
        }
        Ok(finished_in_range(bars, from_ns, to_ns))
    }

    async fn fetch_book(
        &self,
        instrument: &InstrumentId,
        depth: usize,
    ) -> Result<OrderBookL2, VenueError> {
        let product = normalize_product_id(instrument);
        let resp = self
            .client
            .get(format!("{}/products/{product}/book", self.base_url))
            .query(&[("level", "2")])
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let body = read_checked_body(self.id(), resp).await?;
        parse_book_json(&body, instrument, now_ts_ns(), depth)
    }
}
