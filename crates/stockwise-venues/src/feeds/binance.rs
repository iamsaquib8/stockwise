//! Binance public spot market-data feed (keyless REST endpoints).

use crate::http::{
    DEFAULT_TIMEOUT_SECS, build_http_client, map_reqwest_error, now_ts_ns, parse_decimal_str,
    parse_price_str, parse_qty_str, read_checked_body,
};
use crate::traits::{MarketFeed, VenueError, finished_in_range, get_paced};
use async_trait::async_trait;
use reqwest::Client;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use std::time::Duration;
use stockwise_types::{Bar, BookLevel, InstrumentId, OrderBookL2, Price, SessionState, Tick};

const PAGE: usize = 1_000;
const PACE: Duration = Duration::from_millis(100);

/// Default Binance public spot REST API base URL.
pub const DEFAULT_BASE_URL: &str = "https://api.binance.com";

/// Normalize an [`InstrumentId`] into a Binance spot symbol (e.g. `BTC-USD` / `BTCUSDT` -> `BTCUSDT`).
#[must_use]
pub fn normalize_symbol(instrument: &InstrumentId) -> String {
    let upper = instrument.symbol().to_ascii_uppercase();
    // When a quote separator is present (e.g. `BNB-USD`, `F/USD`), inspect the quote
    // token directly so base symbols ending in `B`/`F` are not confused with `BUSD`/`FDUSD`.
    if let Some((base, quote)) = upper.rsplit_once(['-', '/', '_']) {
        let base_clean = base.replace(['-', '/', '_'], "");
        if quote == "USD" && !base_clean.is_empty() {
            return format!("{base_clean}USDT");
        }
        return format!("{base_clean}{quote}");
    }
    // Preserve whole stablecoin quote suffixes (`BUSD`, `FDUSD`) on unseparated symbols.
    if upper.ends_with("BUSD") || upper.ends_with("FDUSD") {
        return upper;
    }
    if let Some(base) = upper.strip_suffix("USD")
        && !base.is_empty()
    {
        return format!("{base}USDT");
    }
    upper
}

/// Map canonical StockWise bar resolution strings to Binance kline intervals.
pub fn map_interval(resolution: &str) -> Result<&'static str, VenueError> {
    match resolution.trim().to_ascii_lowercase().as_str() {
        "1m" => Ok("1m"),
        "5m" => Ok("5m"),
        "15m" => Ok("15m"),
        "1h" => Ok("1h"),
        "1d" => Ok("1d"),
        other => Err(VenueError::Unsupported(format!(
            "binance interval '{other}' not supported"
        ))),
    }
}

/// REST field names, with the one-letter WebSocket `bookTicker` names as aliases.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BookTickerResponse {
    #[serde(alias = "b")]
    bid_price: String,
    #[serde(alias = "B")]
    bid_qty: String,
    #[serde(alias = "a")]
    ask_price: String,
    #[serde(alias = "A")]
    ask_qty: String,
}

#[derive(Deserialize)]
struct DepthResponse {
    bids: Vec<[String; 2]>,
    asks: Vec<[String; 2]>,
}

/// Parse a Binance `/api/v3/ticker/bookTicker` JSON response strictly using `Decimal` strings.
pub fn parse_quote_json(
    body: &str,
    instrument: &InstrumentId,
    ts_ns: i64,
) -> Result<Tick, VenueError> {
    let parsed: BookTickerResponse =
        serde_json::from_str(body).map_err(|e| VenueError::Parse(format!("binance quote: {e}")))?;
    let bid = parse_price_str(&parsed.bid_price, "bidPrice")?;
    let ask = parse_price_str(&parsed.ask_price, "askPrice")?;
    let bid_qty = parse_qty_str(&parsed.bid_qty, "bidQty")?;
    let ask_qty = parse_qty_str(&parsed.ask_qty, "askQty")?;
    let bid_d = bid.as_decimal();
    let ask_d = ask.as_decimal();
    let mid_dec = if let Some(sum) = bid_d.checked_add(ask_d) {
        sum.checked_div(Decimal::TWO)
            .ok_or_else(|| VenueError::Parse("binance quote mid overflow".to_string()))?
    } else {
        let (lo, hi) = if bid_d <= ask_d {
            (bid_d, ask_d)
        } else {
            (ask_d, bid_d)
        };
        let diff = hi
            .checked_sub(lo)
            .ok_or_else(|| VenueError::Parse("binance quote mid overflow".to_string()))?;
        let half_diff = diff
            .checked_div(Decimal::TWO)
            .ok_or_else(|| VenueError::Parse("binance quote mid overflow".to_string()))?;
        lo.checked_add(half_diff)
            .ok_or_else(|| VenueError::Parse("binance quote mid overflow".to_string()))?
    };
    let last = stockwise_types::Price::try_new(mid_dec)
        .map_err(|e| VenueError::Parse(format!("binance quote mid: {e}")))?;
    let size = if bid_qty.as_decimal() >= ask_qty.as_decimal() {
        bid_qty
    } else {
        ask_qty
    };
    let tick = Tick {
        instrument: instrument.clone(),
        ts_ns,
        last,
        size,
        bid: Some(bid),
        ask: Some(ask),
        session: SessionState::Regular,
    };
    tick.validate_l1()
        .map_err(|e| VenueError::Parse(format!("binance quote invariant: {e}")))?;
    Ok(tick)
}

/// Price 24 hours ago (`openPrice`) from a `/api/v3/ticker/24hr` response.
#[must_use]
pub fn parse_24h_open_json(body: &str) -> Option<Price> {
    let root: Value = serde_json::from_str(body).ok()?;
    parse_price_str(root.get("openPrice")?.as_str()?, "openPrice")
        .ok()
        .filter(|p| p.as_decimal() > Decimal::ZERO)
}

/// Parse a Binance `/api/v3/klines` JSON array strictly using `Decimal` strings.
pub fn parse_bars_json(body: &str, instrument: &InstrumentId) -> Result<Vec<Bar>, VenueError> {
    let rows: Vec<Vec<Value>> = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("binance klines: {e}")))?;
    let mut bars = Vec::with_capacity(rows.len());
    for (idx, row) in rows.iter().enumerate() {
        if row.len() < 7 {
            return Err(VenueError::Parse(format!(
                "binance kline row {idx} expected >= 7 fields, got {}",
                row.len()
            )));
        }
        let open_ms = row[0]
            .as_i64()
            .ok_or_else(|| VenueError::Parse(format!("binance kline[{idx}][0] open_time")))?;
        let close_ms = row[6]
            .as_i64()
            .ok_or_else(|| VenueError::Parse(format!("binance kline[{idx}][6] close_time")))?;
        let open = parse_kline_str(&row[1], "open")?;
        let high = parse_kline_str(&row[2], "high")?;
        let low = parse_kline_str(&row[3], "low")?;
        let close = parse_kline_str(&row[4], "close")?;
        let vol_raw = row[5]
            .as_str()
            .ok_or_else(|| VenueError::Parse(format!("binance kline[{idx}][5] volume")))?;
        let bar = Bar {
            instrument: instrument.clone(),
            open_ts_ns: open_ms.saturating_mul(1_000_000),
            close_ts_ns: close_ms.saturating_mul(1_000_000),
            open: parse_price_str(open, "open")?,
            high: parse_price_str(high, "high")?,
            low: parse_price_str(low, "low")?,
            close: parse_price_str(close, "close")?,
            volume: parse_decimal_str(vol_raw, "volume")?,
        };
        bar.validate()
            .map_err(|e| VenueError::Parse(format!("binance kline[{idx}] invariant: {e}")))?;
        bars.push(bar);
    }
    Ok(bars)
}

fn parse_kline_str<'a>(val: &'a Value, field: &str) -> Result<&'a str, VenueError> {
    val.as_str()
        .ok_or_else(|| VenueError::Parse(format!("binance kline expected string for '{field}'")))
}

/// Parse a Binance `/api/v3/depth` JSON response strictly using `Decimal` strings.
pub fn parse_book_json(
    body: &str,
    instrument: &InstrumentId,
    ts_ns: i64,
) -> Result<OrderBookL2, VenueError> {
    parse_book_json_with_depth(body, instrument, ts_ns, None)
}

/// Parse a Binance `/api/v3/depth` JSON response, trimming each side to at most `depth` levels.
pub fn parse_book_json_with_depth(
    body: &str,
    instrument: &InstrumentId,
    ts_ns: i64,
    depth: Option<usize>,
) -> Result<OrderBookL2, VenueError> {
    let parsed: DepthResponse =
        serde_json::from_str(body).map_err(|e| VenueError::Parse(format!("binance depth: {e}")))?;
    let mut bids = parse_levels(&parsed.bids, "bid")?;
    let mut asks = parse_levels(&parsed.asks, "ask")?;
    if let Some(max_levels) = depth {
        bids.truncate(max_levels);
        asks.truncate(max_levels);
    }
    let book = OrderBookL2 {
        instrument: instrument.clone(),
        ts_ns,
        bids,
        asks,
    };
    book.validate_not_crossed()
        .map_err(|e| VenueError::Parse(format!("binance depth invariant: {e}")))?;
    Ok(book)
}

fn parse_levels(raw: &[[String; 2]], side: &str) -> Result<Vec<BookLevel>, VenueError> {
    let mut out = Vec::with_capacity(raw.len());
    for pair in raw {
        out.push(BookLevel {
            price: parse_price_str(&pair[0], &format!("{side}.price"))?,
            qty: parse_qty_str(&pair[1], &format!("{side}.qty"))?,
        });
    }
    Ok(out)
}

/// Keyless Binance spot market-data feed with injectable base URL for testing.
#[derive(Debug, Clone)]
pub struct BinanceFeed {
    base_url: String,
    client: Client,
}

impl BinanceFeed {
    /// Construct a Binance feed targeting [`DEFAULT_BASE_URL`].
    pub fn new() -> Result<Self, VenueError> {
        Self::with_base_url(DEFAULT_BASE_URL)
    }

    /// Construct a Binance feed targeting a custom base URL.
    pub fn with_base_url(base_url: impl Into<String>) -> Result<Self, VenueError> {
        let client = build_http_client(DEFAULT_TIMEOUT_SECS)?;
        Ok(Self::with_client(base_url, client))
    }

    /// Construct a Binance feed with an explicit HTTP client and base URL.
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
impl MarketFeed for BinanceFeed {
    fn id(&self) -> &str {
        "binance"
    }

    async fn fetch_quote(&self, instrument: &InstrumentId) -> Result<Tick, VenueError> {
        let sym = normalize_symbol(instrument);
        let resp = self
            .client
            .get(format!("{}/api/v3/ticker/bookTicker", self.base_url))
            .query(&[("symbol", sym.as_str())])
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
        let sym = normalize_symbol(instrument);
        // Carries the same best bid and ask as `bookTicker`, plus the 24-hour open.
        let resp = self
            .client
            .get(format!("{}/api/v3/ticker/24hr", self.base_url))
            .query(&[("symbol", sym.as_str())])
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let body = read_checked_body(self.id(), resp).await?;
        let tick = parse_quote_json(&body, instrument, now_ts_ns())?;
        Ok((tick, parse_24h_open_json(&body)))
    }

    async fn fetch_bars(
        &self,
        instrument: &InstrumentId,
        resolution: &str,
        limit: usize,
    ) -> Result<Vec<Bar>, VenueError> {
        let sym = normalize_symbol(instrument);
        let interval = map_interval(resolution)?;
        let capped = limit.clamp(1, 1_000).to_string();
        let resp = self
            .client
            .get(format!("{}/api/v3/klines", self.base_url))
            .query(&[
                ("symbol", sym.as_str()),
                ("interval", interval),
                ("limit", capped.as_str()),
            ])
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let body = read_checked_body(self.id(), resp).await?;
        parse_bars_json(&body, instrument)
    }

    async fn fetch_bars_between(
        &self,
        instrument: &InstrumentId,
        resolution: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<Vec<Bar>, VenueError> {
        let sym = normalize_symbol(instrument);
        let interval = map_interval(resolution)?;
        let end_ms = to_ns.div_euclid(1_000_000);
        let mut start_ms = from_ns.div_euclid(1_000_000).max(0);
        let mut bars = Vec::new();
        while start_ms <= end_ms {
            let request = self
                .client
                .get(format!("{}/api/v3/klines", self.base_url))
                .query(&[("symbol", sym.as_str()), ("interval", interval)])
                .query(&[("startTime", start_ms), ("endTime", end_ms)])
                .query(&[("limit", PAGE)]);
            let body = get_paced(self.id(), request, PACE).await?;
            let page = parse_bars_json(&body, instrument)?;
            let full = page.len() >= PAGE;
            let next = page.last().map(|b| b.open_ts_ns / 1_000_000 + 1);
            bars.extend(page);
            match next {
                Some(next) if full && next > start_ms => start_ms = next,
                _ => break,
            }
        }
        Ok(finished_in_range(bars, from_ns, to_ns))
    }

    async fn fetch_book(
        &self,
        instrument: &InstrumentId,
        depth: usize,
    ) -> Result<OrderBookL2, VenueError> {
        let sym = normalize_symbol(instrument);
        let limit = match depth {
            0..=5 => "5",
            6..=10 => "10",
            11..=20 => "20",
            21..=50 => "50",
            51..=100 => "100",
            101..=500 => "500",
            _ => "1000",
        };
        let resp = self
            .client
            .get(format!("{}/api/v3/depth", self.base_url))
            .query(&[("symbol", sym.as_str()), ("limit", limit)])
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        let body = read_checked_body(self.id(), resp).await?;
        parse_book_json_with_depth(&body, instrument, now_ts_ns(), Some(depth))
    }
}
