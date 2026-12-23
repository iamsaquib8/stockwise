//! Yahoo Finance v8 chart market-data feed (US & Indian equities, keyless).

use crate::http::{
    DEFAULT_TIMEOUT_SECS, build_http_client, map_reqwest_error, now_ts_ns, parse_decimal_value,
    parse_optional_price, parse_price_value, read_checked_body,
};
use crate::traits::{MarketFeed, VenueError, finished_in_range, get_paced};
use async_trait::async_trait;
use reqwest::Client;
use rust_decimal::Decimal;
use serde_json::Value;
use std::time::Duration;
use stockwise_types::{Bar, Dividend, InstrumentId, Price, Qty, SessionState, Tick};

const PACE: Duration = Duration::from_millis(300);
const DAY_SECS: i64 = 86_400;
/// Yahoo serves 1-minute bars for the last 30 days only, at most 8 days per request.
const MINUTE_HISTORY_SECS: i64 = 29 * DAY_SECS;
const MINUTE_PAGE_SECS: i64 = 7 * DAY_SECS;

/// Default Yahoo Finance public chart API base URL.
pub const DEFAULT_BASE_URL: &str = "https://query1.finance.yahoo.com";

/// Exchange prefix -> Yahoo ticker suffix, only where the exchange is unambiguous.
pub(crate) const EXCHANGE_SUFFIXES: &[(&str, &str)] = &[
    ("NSE", "NS"),
    ("NSE_EQ", "NS"),
    ("BSE", "BO"),
    ("BSE_EQ", "BO"),
    ("LON", "L"),
    ("LSE", "L"),
    ("XETRA", "DE"),
    ("XETR", "DE"),
    ("ETR", "DE"),
    ("FRA", "F"),
    ("EPA", "PA"),
    ("AMS", "AS"),
    ("EBR", "BR"),
    ("BIT", "MI"),
    ("BME", "MC"),
    ("SWX", "SW"),
    ("STO", "ST"),
    ("CPH", "CO"),
    ("HEL", "HE"),
    ("OSL", "OL"),
    ("TSX", "TO"),
    ("TSXV", "V"),
    ("CVE", "V"),
    ("ASX", "AX"),
    ("NZE", "NZ"),
    ("HKEX", "HK"),
    ("HKG", "HK"),
    ("SEHK", "HK"),
    ("TYO", "T"),
    ("SGX", "SI"),
    ("SHA", "SS"),
    ("SHE", "SZ"),
    ("BVMF", "SA"),
    ("BMV", "MX"),
];

pub(crate) fn exchange_suffix(venue: &str) -> Option<&'static str> {
    EXCHANGE_SUFFIXES
        .iter()
        .find(|(prefix, _)| *prefix == venue)
        .map(|&(_, suffix)| suffix)
}

/// Normalize an [`InstrumentId`] into a Yahoo Finance ticker symbol
/// (e.g. `NSE:RELIANCE` -> `RELIANCE.NS`, `LON:VWRL` -> `VWRL.L`, `HKEX:5` -> `0005.HK`,
/// `NASDAQ:AAPL` -> `AAPL`).
#[must_use]
pub fn normalize_symbol(instrument: &InstrumentId) -> String {
    let symbol = instrument.symbol().to_ascii_uppercase();
    if symbol.starts_with('^') {
        return symbol;
    }
    let Some(suffix) = exchange_suffix(instrument.venue()) else {
        return symbol;
    };
    // Indian tickers are passed through when already dotted.
    if matches!(suffix, "NS" | "BO") {
        return if symbol.contains('.') {
            symbol
        } else {
            format!("{symbol}.{suffix}")
        };
    }
    // Elsewhere a dot is a share class that Yahoo writes as a dash (`RCI.B` -> `RCI-B.TO`).
    let base = symbol
        .strip_suffix(&format!(".{suffix}"))
        .unwrap_or(&symbol)
        .trim_end_matches('.')
        .replace('.', "-");
    match base.parse::<u32>() {
        Ok(code) if suffix == "HK" => format!("{code:04}.HK"),
        _ => format!("{base}.{suffix}"),
    }
}

/// Percent-encode URL-path-sensitive characters in Yahoo tickers (e.g. `M&M.NS` -> `M%26M.NS`,
/// `^NSEI` -> `%5ENSEI`) while leaving alphanumeric, `.`, `-`, and `_` untouched.
fn encode_yahoo_path_symbol(symbol: &str) -> String {
    let mut out = String::with_capacity(symbol.len());
    for b in symbol.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_') {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// Map canonical StockWise bar resolution and requested bar count to Yahoo `(interval, range)`.
pub fn map_interval_and_range(
    resolution: &str,
    limit: usize,
) -> Result<(&'static str, &'static str), VenueError> {
    match resolution.trim().to_ascii_lowercase().as_str() {
        "1m" => Ok(("1m", if limit <= 390 { "1d" } else { "5d" })),
        "5m" => Ok(("5m", if limit <= 78 { "1d" } else { "5d" })),
        "15m" => Ok(("15m", if limit <= 130 { "5d" } else { "1mo" })),
        "1h" => Ok(("60m", if limit <= 200 { "1mo" } else { "3mo" })),
        "1d" => Ok((
            "1d",
            if limit <= 22 {
                "1mo"
            } else if limit <= 66 {
                "3mo"
            } else if limit <= 252 {
                "1y"
            } else {
                "5y"
            },
        )),
        other => Err(VenueError::Unsupported(format!(
            "yahoo interval '{other}' not supported"
        ))),
    }
}

/// Shares, funds and indices from a `/v1/finance/search` reply.
fn parse_search_json(body: &str) -> Result<Vec<(String, String)>, VenueError> {
    let root: Value =
        serde_json::from_str(body).map_err(|e| VenueError::Parse(format!("yahoo search: {e}")))?;
    let text = |quote: &Value, key: &str| {
        let raw = quote.get(key)?.as_str()?;
        Some(raw.chars().filter(|c| !c.is_control()).collect::<String>())
    };
    let quotes = root["quotes"]
        .as_array()
        .ok_or_else(|| VenueError::Parse("yahoo search: no quotes list".into()))?;
    Ok(quotes
        .iter()
        .filter(|quote| {
            matches!(
                quote["quoteType"].as_str(),
                Some("EQUITY" | "ETF" | "INDEX" | "MUTUALFUND")
            )
        })
        .filter_map(|quote| {
            let symbol = text(quote, "symbol")?;
            let name = text(quote, "shortname")
                .or_else(|| text(quote, "longname"))
                .unwrap_or_else(|| symbol.clone());
            Some((symbol, name))
        })
        .collect())
}

fn chart_result(body: &str) -> Result<Value, VenueError> {
    let root: Value =
        serde_json::from_str(body).map_err(|e| VenueError::Parse(format!("yahoo chart: {e}")))?;
    if let Some(err) = root.pointer("/chart/error").filter(|v| !v.is_null()) {
        return Err(VenueError::Parse(format!("yahoo chart error: {err}")));
    }
    root.pointer("/chart/result/0")
        .cloned()
        .ok_or_else(|| VenueError::Parse("yahoo chart missing result[0]".to_string()))
}

/// Parse a Yahoo `/v8/finance/chart/{sym}` JSON payload into a top-of-book [`Tick`],
/// converting JSON numbers through `serde_json::Number::to_string()` -> `Decimal` (no `f64`).
pub fn parse_chart_quote_json(body: &str, instrument: &InstrumentId) -> Result<Tick, VenueError> {
    let result = chart_result(body)?;
    let meta = result
        .get("meta")
        .ok_or_else(|| VenueError::Parse("yahoo chart missing meta".to_string()))?;
    let last_val = meta
        .get("regularMarketPrice")
        .ok_or_else(|| VenueError::Parse("yahoo meta missing regularMarketPrice".to_string()))?;
    let last = parse_price_value(last_val, "regularMarketPrice")?;
    let size = meta
        .get("regularMarketVolume")
        .filter(|v| !v.is_null())
        .map(|v| parse_decimal_value(v, "regularMarketVolume"))
        .transpose()?
        .map_or_else(|| Qty::new(Decimal::ZERO), Qty::new);
    let ts_ns = meta
        .get("regularMarketTime")
        .and_then(Value::as_i64)
        .map_or_else(now_ts_ns, |s| s.saturating_mul(1_000_000_000));
    let bid = parse_optional_price(meta.get("bid"), "bid")?;
    let ask = parse_optional_price(meta.get("ask"), "ask")?;
    let tick = Tick {
        instrument: instrument.clone(),
        ts_ns,
        last,
        size,
        bid,
        ask,
        session: SessionState::Regular,
    };
    tick.validate_l1()
        .map_err(|e| VenueError::Parse(format!("yahoo quote invariant: {e}")))?;
    Ok(tick)
}

/// Previous session's close from a `range=1d` chart payload. Over a longer range
/// `chartPreviousClose` is the close before the range, so only pass one-day bodies.
#[must_use]
pub fn parse_chart_prev_close_json(body: &str) -> Option<Price> {
    let result = chart_result(body).ok()?;
    let meta = result.get("meta")?;
    ["previousClose", "chartPreviousClose"]
        .iter()
        .filter_map(|key| meta.get(key).filter(|v| !v.is_null()))
        .find_map(|v| parse_price_value(v, "previousClose").ok())
        .filter(|p| p.as_decimal() > Decimal::ZERO)
}

/// Parse a Yahoo `/v8/finance/chart/{sym}` JSON payload into ascending OHLCV [`Bar`]s,
/// preserving exact numeric precision via `Number::to_string()` -> `Decimal`.
pub fn parse_chart_bars_json(
    body: &str,
    instrument: &InstrumentId,
    interval_secs: i64,
) -> Result<Vec<Bar>, VenueError> {
    let result = chart_result(body)?;
    let timestamps = result
        .get("timestamp")
        .and_then(Value::as_array)
        .ok_or_else(|| VenueError::Parse("yahoo chart missing timestamp array".to_string()))?;
    let quote = result
        .pointer("/indicators/quote/0")
        .ok_or_else(|| VenueError::Parse("yahoo chart missing indicators.quote[0]".to_string()))?;
    let opens = quote
        .get("open")
        .and_then(Value::as_array)
        .ok_or_else(|| VenueError::Parse("yahoo quote missing open".to_string()))?;
    let highs = quote
        .get("high")
        .and_then(Value::as_array)
        .ok_or_else(|| VenueError::Parse("yahoo quote missing high".to_string()))?;
    let lows = quote
        .get("low")
        .and_then(Value::as_array)
        .ok_or_else(|| VenueError::Parse("yahoo quote missing low".to_string()))?;
    let closes = quote
        .get("close")
        .and_then(Value::as_array)
        .ok_or_else(|| VenueError::Parse("yahoo quote missing close".to_string()))?;
    let volumes = quote.get("volume").and_then(Value::as_array);

    let span_ns = interval_secs.max(1).saturating_mul(1_000_000_000);
    let mut bars = Vec::with_capacity(timestamps.len());
    for (idx, ts_val) in timestamps.iter().enumerate() {
        let Some(open_v) = opens.get(idx).filter(|v| !v.is_null()) else {
            continue;
        };
        let Some(high_v) = highs.get(idx).filter(|v| !v.is_null()) else {
            continue;
        };
        let Some(low_v) = lows.get(idx).filter(|v| !v.is_null()) else {
            continue;
        };
        let Some(close_v) = closes.get(idx).filter(|v| !v.is_null()) else {
            continue;
        };
        let ts_secs = ts_val
            .as_i64()
            .ok_or_else(|| VenueError::Parse(format!("yahoo timestamp[{idx}]")))?;
        let open_ts_ns = ts_secs.saturating_mul(1_000_000_000);
        let close_ts_ns = open_ts_ns.saturating_add(span_ns.saturating_sub(1));
        let volume = volumes
            .and_then(|arr| arr.get(idx))
            .filter(|v| !v.is_null())
            .map(|v| parse_decimal_value(v, "volume"))
            .transpose()?
            .unwrap_or(Decimal::ZERO);

        let bar = Bar {
            instrument: instrument.clone(),
            open_ts_ns,
            close_ts_ns,
            open: parse_price_value(open_v, "open")?,
            high: parse_price_value(high_v, "high")?,
            low: parse_price_value(low_v, "low")?,
            close: parse_price_value(close_v, "close")?,
            volume,
        };
        bar.validate()
            .map_err(|e| VenueError::Parse(format!("yahoo bar[{idx}] invariant: {e}")))?;
        bars.push(bar);
    }
    Ok(bars)
}

/// Dividends of a chart payload requested with `events=div`.
///
/// Yahoo stamps one with the open of its ex-date and gives the amount in the units of its closes:
/// adjusted for every split and bonus since, and in pence for a London share quoted in pence.
/// Closes from before a demerger are scaled down for it too, but most amounts are not, so those
/// dividends count a few percent too high. No event tells of a demerger, so it stays that way.
fn parse_dividends(result: &Value, instrument: &InstrumentId) -> Result<Vec<Dividend>, VenueError> {
    let Some(events) = result
        .pointer("/events/dividends")
        .and_then(Value::as_object)
    else {
        return Ok(Vec::new());
    };
    let mut dividends = Vec::with_capacity(events.len());
    for event in events.values() {
        let (Some(date), Some(amount)) = (
            event.get("date").and_then(Value::as_i64),
            event.get("amount").filter(|v| !v.is_null()),
        ) else {
            return Err(VenueError::Parse(format!("yahoo dividend: {event}")));
        };
        let amount = parse_decimal_value(amount, "dividend")?;
        if amount > Decimal::ZERO {
            dividends.push(Dividend {
                instrument: instrument.clone(),
                ex_ns: date.saturating_mul(1_000_000_000),
                amount,
            });
        }
    }
    dividends.sort_by_key(|d| d.ex_ns);
    Ok(dividends)
}

/// Bars and dividends of one history page. A daily bar closes one session length after it opens, so
/// that the session in `currentTradingPeriod` counts as finished only once it has ended.
/// That bar is also stamped with the session open: Yahoo stamps a live bar with the last
/// trade time. Without the field a daily bar waits until a full day after its stamp.
fn parse_history_page(
    body: &str,
    instrument: &InstrumentId,
    interval: &str,
) -> Result<(Vec<Bar>, Vec<Dividend>), VenueError> {
    let result = chart_result(body)?;
    let dividends = parse_dividends(&result, instrument)?;
    // A range with no trading has no timestamps at all.
    if result.get("timestamp").is_none() {
        return Ok((Vec::new(), dividends));
    }
    let mut bars = parse_chart_bars_json(body, instrument, interval_secs(interval))?;
    // Yahoo stamps the latest session with its last trade, after an empty row at its open.
    let rows = |path: &str| result.pointer(path).and_then(Value::as_array);
    if interval == "1d"
        && let (Some([.., open, live]), Some([.., close, _])) = (
            rows("/timestamp").map(Vec::as_slice),
            rows("/indicators/quote/0/close").map(Vec::as_slice),
        )
        && let (Some(open), Some(live), true) = (open.as_i64(), live.as_i64(), close.is_null())
        && live - open < DAY_SECS
        && let Some(bar) = bars.last_mut()
        && bar.open_ts_ns == live.saturating_mul(1_000_000_000)
    {
        bar.open_ts_ns = open.saturating_mul(1_000_000_000);
    }
    let session = |key: &str| {
        result
            .pointer(&format!("/meta/currentTradingPeriod/regular/{key}"))
            .and_then(Value::as_i64)
            .map(|secs| secs.saturating_mul(1_000_000_000))
    };
    if interval == "1d"
        && let (Some(start), Some(end)) = (session("start"), session("end"))
    {
        let day = DAY_SECS * 1_000_000_000;
        let length = end.saturating_sub(start).clamp(1, day);
        for bar in &mut bars {
            if bar.open_ts_ns >= start && bar.open_ts_ns < end.saturating_add(day / 2) {
                bar.open_ts_ns = start;
            }
            bar.close_ts_ns = bar.open_ts_ns.saturating_add(length - 1);
        }
    }
    Ok((bars, dividends))
}

fn interval_secs(interval: &str) -> i64 {
    match interval {
        "1m" => 60,
        "5m" => 300,
        "15m" => 900,
        "60m" | "1h" => 3600,
        _ => 86_400,
    }
}

/// Keyless Yahoo Finance v8 chart feed with injectable base URL for testing.
#[derive(Debug, Clone)]
pub struct YahooFeed {
    base_url: String,
    client: Client,
}

impl YahooFeed {
    /// Construct a Yahoo feed targeting [`DEFAULT_BASE_URL`].
    pub fn new() -> Result<Self, VenueError> {
        Self::with_base_url(DEFAULT_BASE_URL)
    }

    /// Construct a Yahoo feed targeting a custom base URL.
    pub fn with_base_url(base_url: impl Into<String>) -> Result<Self, VenueError> {
        let client = build_http_client(DEFAULT_TIMEOUT_SECS)?;
        Ok(Self::with_client(base_url, client))
    }

    /// Construct a Yahoo feed with an explicit HTTP client and base URL.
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

    /// Bars and dividends between two times in seconds, or nothing before the listing.
    async fn history_page(
        &self,
        instrument: &InstrumentId,
        interval: &str,
        start: i64,
        stop: i64,
    ) -> Result<(Vec<Bar>, Vec<Dividend>), VenueError> {
        let sym = encode_yahoo_path_symbol(&normalize_symbol(instrument));
        let request = self
            .client
            .get(format!("{}/v8/finance/chart/{sym}", self.base_url))
            .query(&[("interval", interval), ("events", "div")])
            .query(&[("period1", start), ("period2", stop)]);
        match get_paced(self.id(), request, PACE).await {
            Ok(body) => parse_history_page(&body, instrument, interval),
            // Asked for a range before the listing.
            Err(VenueError::Http(detail)) if detail.contains("Data doesn't exist") => {
                Ok((Vec::new(), Vec::new()))
            }
            Err(err) => Err(err),
        }
    }

    /// Send `request`, once more on a new connection when setting the first one up timed out.
    async fn send(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, VenueError> {
        let again = request.try_clone();
        let sent = match (request.send().await, again) {
            (Err(e), Some(again)) if e.is_connect() && e.is_timeout() => again.send().await,
            (sent, _) => sent,
        };
        sent.map_err(|e| map_reqwest_error(self.id(), e))
    }

    /// `(symbol, name)` of the listed instruments matching `query`, best first.
    /// Gives up after two tries of three seconds.
    pub async fn search(&self, query: &str) -> Result<Vec<(String, String)>, VenueError> {
        self.search_within(query, Duration::from_secs(3)).await
    }

    async fn search_within(
        &self,
        query: &str,
        limit: Duration,
    ) -> Result<Vec<(String, String)>, VenueError> {
        // Yahoo answers in about a second or, now and then, not at all on that connection.
        match self.search_once(query, limit).await {
            Err(VenueError::Timeout(_)) => self.search_once(query, limit).await,
            answered => answered,
        }
    }

    async fn search_once(
        &self,
        query: &str,
        limit: Duration,
    ) -> Result<Vec<(String, String)>, VenueError> {
        let resp = self
            .client
            .get(format!("{}/v1/finance/search", self.base_url))
            .query(&[("q", query), ("quotesCount", "8"), ("newsCount", "0")])
            .timeout(limit)
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        parse_search_json(&read_checked_body(self.id(), resp).await?)
    }
}

#[async_trait]
impl MarketFeed for YahooFeed {
    fn id(&self) -> &str {
        "yahoo"
    }

    async fn fetch_quote(&self, instrument: &InstrumentId) -> Result<Tick, VenueError> {
        Ok(self.fetch_quote_with_prev_close(instrument).await?.0)
    }

    async fn fetch_quote_with_prev_close(
        &self,
        instrument: &InstrumentId,
    ) -> Result<(Tick, Option<Price>), VenueError> {
        let sym = encode_yahoo_path_symbol(&normalize_symbol(instrument));
        let request = self
            .client
            .get(format!("{}/v8/finance/chart/{sym}", self.base_url))
            .query(&[("interval", "1d"), ("range", "1d")]);
        let resp = self.send(request).await?;
        let body = read_checked_body(self.id(), resp).await?;
        let tick = parse_chart_quote_json(&body, instrument)?;
        Ok((tick, parse_chart_prev_close_json(&body)))
    }

    async fn fetch_bars(
        &self,
        instrument: &InstrumentId,
        resolution: &str,
        limit: usize,
    ) -> Result<Vec<Bar>, VenueError> {
        let sym = encode_yahoo_path_symbol(&normalize_symbol(instrument));
        let (interval, range) = map_interval_and_range(resolution, limit)?;
        let request = self
            .client
            .get(format!("{}/v8/finance/chart/{sym}", self.base_url))
            .query(&[("interval", interval), ("range", range)]);
        let resp = self.send(request).await?;
        let body = read_checked_body(self.id(), resp).await?;
        let mut bars = parse_chart_bars_json(&body, instrument, interval_secs(interval))?;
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
        self.fetch_history_between(instrument, resolution, from_ns, to_ns)
            .await
            .map(|(bars, _)| bars)
    }

    fn has_dividends(&self, instrument: &InstrumentId) -> bool {
        !instrument.symbol().starts_with('^')
    }

    async fn fetch_history_between(
        &self,
        instrument: &InstrumentId,
        resolution: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<(Vec<Bar>, Vec<Dividend>), VenueError> {
        let (interval, _) = map_interval_and_range(resolution, 1)?;
        let now = now_ts_ns() / 1_000_000_000;
        let end = (to_ns.div_euclid(1_000_000_000) + 1).min(now + 1);
        let mut start = from_ns.div_euclid(1_000_000_000);
        let (mut bars, mut dividends) = (Vec::new(), Vec::new());
        let page = if interval == "1m" {
            let oldest = now - MINUTE_HISTORY_SECS;
            // Minute bars saved earlier can be older than Yahoo's; dividends still go back that far.
            if start < oldest && self.has_dividends(instrument) {
                let (_, older) = self
                    .history_page(instrument, "1d", start, oldest.min(end))
                    .await?;
                dividends.extend(older);
            }
            start = start.max(oldest);
            MINUTE_PAGE_SECS
        } else {
            i64::MAX
        };
        while start < end {
            let stop = start.saturating_add(page).min(end);
            let (more, paid) = self.history_page(instrument, interval, start, stop).await?;
            bars.extend(more);
            dividends.extend(paid);
            start = stop;
        }
        dividends.retain(|d| (from_ns..=to_ns).contains(&d.ex_ns));
        dividends.sort_by_key(|d| d.ex_ns);
        // Two pages can both report the ex-date they meet on.
        dividends.dedup_by_key(|d| d.ex_ns);
        Ok((finished_in_range(bars, from_ns, to_ns), dividends))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn a_search_reply_needs_a_quotes_list() {
        assert_eq!(parse_search_json(r#"{"quotes":[]}"#).unwrap(), []);
        assert!(parse_search_json(r#"{"quotes":null}"#).is_err());
        assert!(parse_search_json("{}").is_err());
    }

    #[tokio::test]
    async fn a_connection_that_stalls_is_tried_once_more() {
        // Accepts, but never answers the TLS handshake.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = Client::builder()
            .connect_timeout(Duration::from_millis(300))
            .build()
            .unwrap();
        let url = format!("https://{}", listener.local_addr().unwrap());
        let feed = YahooFeed::with_client(url, client);
        let id: InstrumentId = "ZEEL.NS".parse().unwrap();
        let err = feed.fetch_quote(&id).await.unwrap_err();
        assert!(matches!(err, VenueError::Timeout(_)), "{err}");
        assert!(feed.fetch_bars(&id, "1d", 5).await.is_err());
        listener.set_nonblocking(true).unwrap();
        let tries = std::iter::from_fn(|| listener.accept().ok()).count();
        assert_eq!(tries, 4, "two for the quote, two for the bars");
    }

    #[tokio::test]
    async fn a_search_that_hangs_is_tried_once_more() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let feed =
            YahooFeed::with_base_url(format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let limit = Duration::from_millis(500);
        let server = std::thread::spawn(move || {
            let hung = listener.accept().unwrap();
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 4096]).unwrap();
            let body =
                r#"{"quotes":[{"symbol":"ZEEL.NS","shortname":"Zee","quoteType":"EQUITY"}]}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            drop(stream);
            (listener, hung)
        });
        let found = feed.search_within("Zee", limit).await.unwrap();
        assert_eq!(found, [("ZEEL.NS".to_string(), "Zee".to_string())]);

        // Nothing answers any more: two tries, then the timeout is reported.
        let _open = server.join().unwrap();
        let err = feed.search_within("Zee", limit).await.unwrap_err();
        assert!(matches!(err, VenueError::Timeout(_)), "{err}");
    }

    #[test]
    fn a_finished_sydney_friday_keeps_its_open_when_monday_is_already_named() {
        // Opens at 23:00 UTC the evening before; Friday's last trade is at 05:14 UTC.
        let page = |thursday: &str| {
            format!(
                r#"{{"chart":{{"result":[{{"meta":{{"currentTradingPeriod":{{"regular":{{"start":1797807600,"end":1797829920}}}}}},
                "timestamp":[1797462000,1797548400,1797570895],"indicators":{{"quote":[{{"open":[58,{thursday},59],"high":[58,{thursday},59],
                "low":[58,{thursday},59],"close":[58,{thursday},59],"volume":[1,{thursday},1]}}]}}}}]}}}}"#
            )
        };
        let bhp: InstrumentId = "BHP.AX".parse().unwrap();
        let opens = |thursday: &str| -> Vec<i64> {
            let (bars, _) = parse_history_page(&page(thursday), &bhp, "1d").unwrap();
            bars.iter().map(|b| b.open_ts_ns / 1_000_000_000).collect()
        };
        assert_eq!(opens("null"), [1_797_462_000, 1_797_548_400]);
        // With a price of its own, the row before is another session.
        assert_eq!(opens("57").len(), 3);
    }

    #[test]
    fn dividends_keep_their_exact_amount_and_the_open_of_the_ex_date() {
        // AAPL around its 4:1 split of 31 August 2020: 0.82 was paid in August, before it.
        let body = r#"{"chart":{"result":[{"meta":{},"events":{"dividends":{
            "1604673000":{"amount":0.205,"date":1604673000},
            "1596807000":{"amount":0.205,"date":1596807000},
            "1580000000":{"amount":0,"date":1580000000}}}}]}}"#;
        let aapl: InstrumentId = "AAPL".parse().unwrap();
        let (bars, paid) = parse_history_page(body, &aapl, "1d").unwrap();
        assert!(bars.is_empty());
        let rows: Vec<_> = paid.iter().map(|d| (d.ex_ns, d.amount)).collect();
        assert_eq!(
            rows,
            [
                (1_596_807_000_000_000_000, dec!(0.205)),
                (1_604_673_000_000_000_000, dec!(0.205))
            ]
        );
        let odd = body.replace("\"amount\":0.205,", "");
        assert!(parse_history_page(&odd, &aapl, "1d").is_err());
        assert!(
            !YahooFeed::new()
                .unwrap()
                .has_dividends(&"^GSPC".parse().unwrap())
        );
    }
}
