//! Yahoo Finance v8 chart market-data feed (US & Indian equities, keyless).

use crate::feeds::unit;
use crate::http::{
    DEFAULT_TIMEOUT_SECS, build_http_client, map_reqwest_error, now_ts_ns, parse_decimal_value,
    parse_optional_price, parse_price_value, read_checked_body,
};
use crate::traits::{
    History, MarketFeed, OddBar, VenueError, finished_in_range, finished_odd_in_range, get_paced,
};
use async_trait::async_trait;
use reqwest::Client;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::Value;
use std::time::Duration;
use stockwise_bus::hours;
use stockwise_types::{
    Bar, Dividend, InstrumentId, Price, Qty, SessionState, Split, SplitRatio, Tick,
};

const PACE: Duration = Duration::from_millis(300);
const DAY_SECS: i64 = 86_400;
/// Yahoo serves 1-minute bars for the last 30 days only, at most 8 days per request.
const MINUTE_HISTORY_SECS: i64 = 29 * DAY_SECS;
const MINUTE_PAGE_SECS: i64 = 7 * DAY_SECS;
const MAX_SEARCH_SYMBOL_CHARS: usize = 32;
const MAX_SEARCH_NAME_CHARS: usize = 80;
const MAX_SEARCH_EXCHANGE_CHARS: usize = 40;
const MAX_SEARCH_CURRENCY_CHARS: usize = 16;

/// A listed instrument returned by Yahoo Finance's `/v1/finance/search`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchMatch {
    /// Yahoo ticker symbol (e.g. `INFY.NS`, `AAPL`).
    pub symbol: String,
    /// Company or fund name, if Yahoo returned one.
    pub name: Option<String>,
    /// Exchange display name or code, if Yahoo returned one.
    pub exchange: Option<String>,
    /// Currency code, if Yahoo returned one.
    pub currency: Option<String>,
}

/// Default Yahoo Finance public chart API base URL.
pub const DEFAULT_BASE_URL: &str = "https://query1.finance.yahoo.com";

/// Normalize an [`InstrumentId`] into a Yahoo Finance ticker symbol
/// (e.g. `NSE:RELIANCE` -> `RELIANCE.NS`, `LON:VWRL` -> `VWRL.L`, `HKEX:5` -> `0005.HK`,
/// `NASDAQ:AAPL` -> `AAPL`).
#[must_use]
pub fn normalize_symbol(instrument: &InstrumentId) -> String {
    instrument.yahoo_ticker()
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

/// Shares, funds and indices from a `/v1/finance/search` reply, keeping exchange and currency
/// when Yahoo includes them. Text fields from outside are stripped of control characters and
/// capped in length; oversized or control-containing symbols are dropped rather than altered.
fn parse_search_matches(body: &str) -> Result<Vec<SearchMatch>, VenueError> {
    let root: Value =
        serde_json::from_str(body).map_err(|e| VenueError::Parse(format!("yahoo search: {e}")))?;
    let quotes = root["quotes"]
        .as_array()
        .ok_or_else(|| VenueError::Parse("yahoo search: no quotes list".into()))?;
    let clean = |quote: &Value, key: &str, max_chars: usize| -> Option<String> {
        let raw = quote.get(key)?.as_str()?;
        let text: String = raw
            .chars()
            .filter(|c| !c.is_control())
            .collect::<String>()
            .trim()
            .chars()
            .take(max_chars)
            .collect();
        let text = text.trim().to_string();
        (!text.is_empty()).then_some(text)
    };
    Ok(quotes
        .iter()
        .filter(|quote| {
            matches!(
                quote["quoteType"].as_str(),
                Some("EQUITY" | "ETF" | "INDEX" | "MUTUALFUND")
            )
        })
        .filter_map(|quote| {
            let raw_symbol = quote.get("symbol")?.as_str()?;
            if raw_symbol.chars().any(char::is_control) {
                return None;
            }
            let symbol = raw_symbol.trim();
            if symbol.is_empty() || symbol.chars().count() > MAX_SEARCH_SYMBOL_CHARS {
                return None;
            }
            let name = clean(quote, "shortname", MAX_SEARCH_NAME_CHARS)
                .or_else(|| clean(quote, "longname", MAX_SEARCH_NAME_CHARS));
            let exchange = clean(quote, "exchDisp", MAX_SEARCH_EXCHANGE_CHARS)
                .or_else(|| clean(quote, "exchange", MAX_SEARCH_EXCHANGE_CHARS));
            let currency = clean(quote, "currency", MAX_SEARCH_CURRENCY_CHARS);
            Some(SearchMatch {
                symbol: symbol.to_string(),
                name,
                exchange,
                currency,
            })
        })
        .collect())
}

/// The first result of a chart answer, its prices in the main currency of the listing.
fn chart_result(body: &str) -> Result<Value, VenueError> {
    let root: Value =
        serde_json::from_str(body).map_err(|e| VenueError::Parse(format!("yahoo chart: {e}")))?;
    if let Some(err) = root.pointer("/chart/error").filter(|v| !v.is_null()) {
        return Err(VenueError::Parse(format!("yahoo chart error: {err}")));
    }
    let result = root
        .pointer("/chart/result/0")
        .cloned()
        .ok_or_else(|| VenueError::Parse("yahoo chart missing result[0]".to_string()))?;
    unit::to_main(result)
}

/// Parse a Yahoo `/v8/finance/chart/{sym}` JSON payload into a top-of-book [`Tick`],
/// converting JSON numbers through `serde_json::Number::to_string()` -> `Decimal` (no `f64`).
pub fn parse_chart_quote_json(body: &str, instrument: &InstrumentId) -> Result<Tick, VenueError> {
    let result = chart_result(body)?;
    let instrument = &unit::with_unit(&result, instrument)?;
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
/// Bars at whose open or close nobody can have traded are left out.
pub fn parse_chart_bars_json(
    body: &str,
    instrument: &InstrumentId,
    interval_secs: i64,
) -> Result<Vec<Bar>, VenueError> {
    parse_bars_and_odd(body, instrument, interval_secs).map(|(bars, _)| bars)
}

/// With this many bars and not one that fits, the answer is wrong and not a day in it.
const ALL_ODD: usize = 20;

/// [`parse_chart_bars_json`] plus the bars that were left out or got a wider range.
fn parse_bars_and_odd(
    body: &str,
    instrument: &InstrumentId,
    interval_secs: i64,
) -> Result<(Vec<Bar>, Vec<OddBar>), VenueError> {
    let result = chart_result(body)?;
    let instrument = &unit::with_unit(&result, instrument)?;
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
    let mut odd = Vec::new();
    let offset = result
        .pointer("/meta/gmtoffset")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut before = None;
    let before_all = result
        .pointer("/meta/chartPreviousClose")
        .and_then(|v| parse_decimal_value(v, "chartPreviousClose").ok());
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

        let (open, close) = (
            parse_decimal_value(open_v, "open")?,
            parse_decimal_value(close_v, "close")?,
        );
        let quoted = (
            parse_decimal_value(low_v, "low")?,
            parse_decimal_value(high_v, "high")?,
        );
        let repeats = match before.replace(close) {
            Some(before) => open == before,
            // This one comes rounded to a few decimals.
            None => before_all.is_some_and(|b: Decimal| (open - b).abs() <= b * dec!(0.0001)),
        };
        let range = unit::range_with((open, close), quoted, repeats);
        if range != Some(quoted) {
            odd.push(OddBar {
                close: Some(close),
                ..OddBar::new(open_ts_ns, close_ts_ns, offset, range.is_none())
            });
        }
        let Some((low, high)) = range else {
            continue;
        };
        let price = |p| Price::try_new(p).map_err(|e| VenueError::Parse(format!("yahoo: {e}")));
        let bar = Bar {
            instrument: instrument.clone(),
            open_ts_ns,
            close_ts_ns,
            open: price(open)?,
            high: price(high)?,
            low: price(low)?,
            close: price(close)?,
            volume,
        };
        bar.validate()
            .map_err(|e| VenueError::Parse(format!("yahoo bar[{idx}] invariant: {e}")))?;
        bars.push(bar);
    }
    if bars.is_empty() && odd.len() >= ALL_ODD {
        return Err(VenueError::Parse(format!(
            "yahoo: the open or close of all {} bars of {instrument} lies outside their low and high",
            odd.len()
        )));
    }
    Ok((bars, odd))
}

/// Dividends of a chart payload requested with `events=div`.
///
/// Yahoo stamps one with the open of its ex-date and gives the amount in the units of its closes:
/// adjusted for every split and bonus since. For a London share quoted in pence both are in pence,
/// whatever currency the company declared, and both are in pounds here.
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

/// Splits of a chart payload requested with `events=split`.
///
/// Yahoo stamps one with the open of the first session in new shares. A bonus issue of one for one is a
/// split of 2 for 1, and a spin-off is one with an odd ratio such as 1281 for 1000.
fn parse_splits(result: &Value, instrument: &InstrumentId) -> Vec<Split> {
    let events = result.pointer("/events/splits").and_then(Value::as_object);
    let mut splits: Vec<_> = events
        .into_iter()
        .flat_map(|events| events.values())
        .filter_map(|event| {
            let side = |key: &str| parse_decimal_value(event.get(key)?, key).ok();
            Some(Split {
                instrument: instrument.clone(),
                ex_ns: event.get("date")?.as_i64()?.saturating_mul(1_000_000_000),
                ratio: side("numerator")
                    .zip(side("denominator"))
                    .and_then(|(new, old)| SplitRatio::try_new(new, old)),
            })
        })
        .collect();
    splits.sort_by_key(|s| s.ex_ns);
    splits
}

/// The last listed day when Yahoo has not published its close, which can take 10 hours and more: it
/// closes at `regularMarketPrice`, Yahoo's last price of the regular session. `None` when that
/// session may still run or anything does not fit, so that the day stays missing.
fn unofficial_bar(result: &Value, instrument: &InstrumentId) -> Option<Bar> {
    let meta = result.get("meta")?;
    let secs = |path: &str| meta.pointer(path).and_then(Value::as_i64);
    let stamps = result.get("timestamp")?.as_array()?;
    let (idx, mut opened) = (stamps.len().checked_sub(1)?, stamps.last()?.as_i64()?);
    let quote = result.pointer("/indicators/quote/0")?;
    let cell = |key: &str| quote.get(key)?.get(idx);
    if !cell("close")?.is_null() {
        return None;
    }

    let offset = secs("/gmtoffset")?;
    let day = |ts: i64| (ts + offset).div_euclid(DAY_SECS);
    let priced = secs("/regularMarketTime")?;
    let start = secs("/currentTradingPeriod/regular/start")?;
    let end = secs("/currentTradingPeriod/regular/end")?;
    // Yahoo moves on to the next session some time after one ends.
    let over = start > priced || (day(start) == day(opened) && start < end && priced >= end);
    if day(priced) != day(opened) || !over {
        return None;
    }
    // Stamped with its last trade, the session opened at the empty row before. While the session is
    // still the current one, the caller knows its open.
    if opened == priced && start > priced {
        let before = idx.checked_sub(1)?;
        opened = stamps.get(before)?.as_i64()?;
        if !quote.get("close")?.get(before)?.is_null() || day(opened) != day(priced) {
            return None;
        }
    }

    let price = |key: &str| parse_price_value(cell(key)?, key).ok();
    let (high, low) = (price("high")?, price("low")?);
    let last = parse_price_value(meta.get("regularMarketPrice")?, "regularMarketPrice").ok()?;
    // Highs and lows come as rounded 32-bit numbers, so a close at the low can be a hair below it.
    let hair = high.as_decimal() * dec!(0.000001);
    if last.as_decimal() < low.as_decimal() - hair || last.as_decimal() > high.as_decimal() + hair {
        return None;
    }
    let volume = cell("volume").and_then(|v| parse_decimal_value(v, "volume").ok());
    let open_ts_ns = opened.checked_mul(1_000_000_000)?;
    let bar = Bar {
        instrument: instrument.clone(),
        open_ts_ns,
        close_ts_ns: open_ts_ns + DAY_SECS * 1_000_000_000 - 1,
        open: price("open")?,
        high,
        low,
        close: last.max(low).min(high),
        volume: volume.unwrap_or(Decimal::ZERO),
    };
    bar.validate().ok()?;
    Some(bar)
}

/// A full session in New York, 09:30 to 16:00.
const US_SESSION_NS: i64 = 23_400 * 1_000_000_000;

/// Bars and dividends of one history page. A daily bar closes one session length after it opens, so
/// that the session in `currentTradingPeriod` counts as finished only once it has ended.
/// That bar is also stamped with the session open: Yahoo stamps a live bar with the last
/// trade time. Without the field a daily bar waits until a full day after its stamp.
fn parse_history_page(
    body: &str,
    instrument: &InstrumentId,
    interval: &str,
) -> Result<History, VenueError> {
    let result = chart_result(body)?;
    let instrument = &unit::with_unit(&result, instrument)?;
    let dividends = parse_dividends(&result, instrument)?;
    let splits = parse_splits(&result, instrument);
    let session = |key: &str| {
        result
            .pointer(&format!("/meta/currentTradingPeriod/regular/{key}"))
            .and_then(Value::as_i64)
            .map(|secs| secs.saturating_mul(1_000_000_000))
    };
    let hours = (interval == "1d")
        .then(|| session("start").zip(session("end")))
        .flatten()
        .filter(|(start, end)| start < end);
    // A range with no trading has no timestamps at all.
    if result.get("timestamp").is_none() {
        return Ok(History {
            dividends,
            splits,
            hours,
            ..History::default()
        });
    }
    let (mut bars, mut odd) = parse_bars_and_odd(body, instrument, interval_secs(interval))?;
    // Yahoo stamps the latest session with its last trade, after an empty row at its open.
    let rows = |path: &str| result.pointer(path).and_then(Value::as_array);
    if interval == "1d"
        && let (Some([.., open, live]), Some([.., close, _])) = (
            rows("/timestamp").map(Vec::as_slice),
            rows("/indicators/quote/0/close").map(Vec::as_slice),
        )
        && let (Some(open), Some(live), true) = (open.as_i64(), live.as_i64(), close.is_null())
        && live - open < DAY_SECS
    {
        let opens = bars.last_mut().map(|b| &mut b.open_ts_ns).into_iter();
        for stamp in opens.chain(odd.last_mut().map(|b| &mut b.open_ts_ns)) {
            if *stamp == live.saturating_mul(1_000_000_000) {
                *stamp = open.saturating_mul(1_000_000_000);
            }
        }
    }
    let mut unofficial = (interval == "1d")
        .then(|| unofficial_bar(&result, instrument))
        .flatten();
    if let Some((start, end)) = hours {
        let day = DAY_SECS * 1_000_000_000;
        let length = end.saturating_sub(start).clamp(1, day);
        // On a half day in New York, the days before it were longer.
        let usual = if instrument.is_us_listing() {
            length.max(US_SESSION_NS)
        } else {
            length
        };
        let all = bars.iter_mut().chain(&mut unofficial);
        let all = all.map(|b| (&mut b.open_ts_ns, &mut b.close_ts_ns));
        let odd = odd
            .iter_mut()
            .map(|b| (&mut b.open_ts_ns, &mut b.close_ts_ns));
        for (open_ts_ns, close_ts_ns) in all.chain(odd) {
            let length = if *open_ts_ns < start { usual } else { length };
            if *open_ts_ns >= start && *open_ts_ns < end.saturating_add(day / 2) {
                *open_ts_ns = start;
            }
            *close_ts_ns = open_ts_ns.saturating_add(length - 1);
        }
        // Once Yahoo describes the next session, that length can be wrong for this one: only one of
        // the two may be a half day. Sessions end on the half hour, just before Yahoo's last price.
        // A last trade can fall there as well, so a day only gets shorter for the one early close New
        // York has, at 13:00.
        let meta = |key: &str| result.pointer(key).and_then(Value::as_i64);
        let priced = meta("/meta/regularMarketTime")
            .filter(|secs| secs.rem_euclid(1_800) < 60)
            .map(|secs| secs - secs.rem_euclid(1_800));
        if let (Some(bar), Some(secs)) = (&mut unofficial, priced)
            && let ended = secs.saturating_mul(1_000_000_000)
            && ended < start
        {
            let local = secs + meta("/meta/gmtoffset").unwrap_or(0);
            let early = instrument.is_us_listing() && local.rem_euclid(DAY_SECS) == 13 * 3_600;
            if early || ended > bar.close_ts_ns {
                bar.close_ts_ns = ended - 1;
            }
        }
    }
    // A day that Yahoo lists twice counts once, with its final bar.
    let last = bars
        .last()
        .map(|b| b.open_ts_ns.div_euclid(DAY_SECS * 1_000_000_000));
    unofficial =
        unofficial.filter(|b| last < Some(b.open_ts_ns.div_euclid(DAY_SECS * 1_000_000_000)));
    Ok(History {
        bars,
        dividends,
        splits,
        unofficial,
        hours,
        odd,
    })
}

/// Leave out the day whose closing price can still change, as if its session were still running.
fn keep_final_days(history: &mut History, instrument: &InstrumentId, now_ns: i64) {
    history.bars.retain(|b| hours::is_final_day(b, now_ns));
    let unofficial = history.unofficial.take();
    history.unofficial = unofficial.filter(|b| hours::is_final_day(b, now_ns));
    let is_final =
        |o: &OddBar| hours::close_final_ns(instrument, o.open_ts_ns, o.close_ts_ns) <= now_ns;
    history.odd.retain(is_final);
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

    pub(super) fn client(&self) -> &Client {
        &self.client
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
    ) -> Result<History, VenueError> {
        let sym = encode_yahoo_path_symbol(&normalize_symbol(instrument));
        let request = self
            .client
            .get(format!("{}/v8/finance/chart/{sym}", self.base_url))
            .query(&[("interval", interval), ("events", "div,split")])
            .query(&[("period1", start), ("period2", stop)]);
        match get_paced(self.id(), request, PACE).await {
            Ok(body) => parse_history_page(&body, instrument, interval),
            // Asked for a range before the listing.
            Err(VenueError::Http(detail)) if detail.contains("Data doesn't exist") => {
                Ok(History::default())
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

    /// Detailed matches from Yahoo's `/v1/finance/search` for `query`, best first.
    /// Gives up after two tries of three seconds.
    pub async fn search_matches(&self, query: &str) -> Result<Vec<SearchMatch>, VenueError> {
        parse_search_matches(
            &self
                .search_body_within(query, Duration::from_secs(3))
                .await?,
        )
    }

    async fn search_within(
        &self,
        query: &str,
        limit: Duration,
    ) -> Result<Vec<(String, String)>, VenueError> {
        parse_search_json(&self.search_body_within(query, limit).await?)
    }

    async fn search_body_within(&self, query: &str, limit: Duration) -> Result<String, VenueError> {
        // Yahoo answers in about a second or, now and then, not at all on that connection.
        match self.search_body_once(query, limit).await {
            Err(VenueError::Timeout(_)) => self.search_body_once(query, limit).await,
            answered => answered,
        }
    }

    async fn search_body_once(&self, query: &str, limit: Duration) -> Result<String, VenueError> {
        let resp = self
            .client
            .get(format!("{}/v1/finance/search", self.base_url))
            .query(&[("q", query), ("quotesCount", "8"), ("newsCount", "0")])
            .timeout(limit)
            .send()
            .await
            .map_err(|e| map_reqwest_error(self.id(), e))?;
        read_checked_body(self.id(), resp).await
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
        self.fetch_bars_and_odd(instrument, resolution, limit)
            .await
            .map(|(bars, _)| bars)
    }

    async fn fetch_bars_and_odd(
        &self,
        instrument: &InstrumentId,
        resolution: &str,
        limit: usize,
    ) -> Result<(Vec<Bar>, Vec<OddBar>), VenueError> {
        let sym = encode_yahoo_path_symbol(&normalize_symbol(instrument));
        let (interval, range) = map_interval_and_range(resolution, limit)?;
        let request = self
            .client
            .get(format!("{}/v8/finance/chart/{sym}", self.base_url))
            .query(&[("interval", interval), ("range", range)]);
        let resp = self.send(request).await?;
        let body = read_checked_body(self.id(), resp).await?;
        let (mut bars, mut odd) = parse_bars_and_odd(&body, instrument, interval_secs(interval))?;
        if limit > 0 && bars.len() > limit {
            let drop_count = bars.len() - limit;
            bars.drain(..drop_count);
            odd.retain(|o| o.open_ts_ns >= bars[0].open_ts_ns);
        }
        Ok((bars, odd))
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
        self.fetch_history(instrument, resolution, from_ns, to_ns)
            .await
            .map(|history| (history.bars, history.dividends))
    }

    async fn fetch_history(
        &self,
        instrument: &InstrumentId,
        resolution: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<History, VenueError> {
        let (interval, _) = map_interval_and_range(resolution, 1)?;
        let now = now_ts_ns() / 1_000_000_000;
        let end = (to_ns.div_euclid(1_000_000_000) + 1).min(now + 1);
        let mut start = from_ns.div_euclid(1_000_000_000);
        let (mut bars, mut dividends, mut splits) = (Vec::new(), Vec::new(), Vec::new());
        let (mut unofficial, mut hours) = (None, None);
        let mut odd = Vec::new();
        let page = if interval == "1m" {
            let oldest = now - MINUTE_HISTORY_SECS;
            // Minute bars saved earlier can be older than Yahoo's; dividends still go back that far.
            if start < oldest && self.has_dividends(instrument) {
                let older = self
                    .history_page(instrument, "1d", start, oldest.min(end))
                    .await?;
                dividends.extend(older.dividends);
            }
            start = start.max(oldest);
            MINUTE_PAGE_SECS
        } else {
            i64::MAX
        };
        while start < end {
            let stop = start.saturating_add(page).min(end);
            let page = self.history_page(instrument, interval, start, stop).await?;
            bars.extend(page.bars);
            dividends.extend(page.dividends);
            splits.extend(page.splits);
            unofficial = page.unofficial;
            hours = page.hours;
            odd.extend(page.odd);
            start = stop;
        }
        dividends.retain(|d| (from_ns..=to_ns).contains(&d.ex_ns));
        dividends.sort_by_key(|d| d.ex_ns);
        // Two pages can both report the ex-date they meet on.
        dividends.dedup_by_key(|d| d.ex_ns);
        splits.retain(|s| (from_ns..=to_ns).contains(&s.ex_ns));
        splits.dedup();
        let mut history = History {
            bars: finished_in_range(bars, from_ns, to_ns),
            dividends,
            splits,
            unofficial: finished_in_range(unofficial.into_iter().collect(), from_ns, to_ns).pop(),
            hours,
            odd: finished_odd_in_range(odd, from_ns, to_ns),
        };
        if interval == "1d" {
            keep_final_days(&mut history, instrument, now_ts_ns());
        }
        Ok(history)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_search_reply_needs_a_quotes_list() {
        assert_eq!(parse_search_json(r#"{"quotes":[]}"#).unwrap(), []);
        assert!(parse_search_json(r#"{"quotes":null}"#).is_err());
        assert!(parse_search_json("{}").is_err());
        assert_eq!(parse_search_matches(r#"{"quotes":[]}"#).unwrap(), []);
        assert!(parse_search_matches(r#"{"quotes":null}"#).is_err());
        assert!(parse_search_matches("{}").is_err());
    }

    #[test]
    fn search_matches_sanitize_and_keep_exchange_and_currency() {
        let long_name = "B".repeat(100);
        let long_exchange = "E".repeat(60);
        let long_symbol = format!("{}.NS", "Z".repeat(33));
        let body = format!(
            r#"{{"quotes":[
                {{"symbol":"INFY.NS","shortname":"Infosys\u0007 {long_name}","exchDisp":"NSE\n","exchange":"NSI","currency":"INR\u0007","quoteType":"EQUITY"}},
                {{"symbol":"INFY.BO","longname":"Infosys BSE","exchange":"{long_exchange}","quoteType":"EQUITY"}},
                {{"symbol":"BAD\u0007SYM","shortname":"Drop Me","quoteType":"EQUITY"}},
                {{"symbol":"{long_symbol}","shortname":"Too Long","quoteType":"EQUITY"}},
                {{"symbol":"EURUSD=X","shortname":"FX","quoteType":"CURRENCY"}},
                {{"symbol":"PLAIN","quoteType":"ETF"}}
            ]}}"#
        );
        let matches = parse_search_matches(&body).unwrap();
        // 6 input quotes - 1 control symbol - 1 oversized symbol - 1 CURRENCY = 3 matches.
        assert_eq!(matches.len(), 3);
        assert_eq!(matches[0].symbol, "INFY.NS");
        assert_eq!(matches[0].name.as_deref().unwrap().chars().count(), 80);
        assert!(!matches[0].name.as_deref().unwrap().contains('\u{7}'));
        assert_eq!(matches[0].exchange.as_deref(), Some("NSE"));
        assert_eq!(matches[0].currency.as_deref(), Some("INR"));
        assert_eq!(matches[1].symbol, "INFY.BO");
        assert_eq!(matches[1].name.as_deref(), Some("Infosys BSE"));
        assert_eq!(matches[1].exchange.as_deref().unwrap().chars().count(), 40);
        assert_eq!(matches[1].currency, None);
        assert_eq!(matches[2].symbol, "PLAIN");
        assert_eq!(matches[2].name, None);
        assert_eq!(matches[2].exchange, None);
        assert_eq!(matches[2].currency, None);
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
            let bars = parse_history_page(&page(thursday), &bhp, "1d")
                .unwrap()
                .bars;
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
        let page = parse_history_page(body, &aapl, "1d").unwrap();
        assert!(page.bars.is_empty());
        let rows: Vec<_> = page.dividends.iter().map(|d| (d.ex_ns, d.amount)).collect();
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

    /// As Yahoo answered for NVIDIA, Reliance's bonus issue of one for one, and General Electric's reverse
    /// split and later spin-off.
    #[test]
    fn splits_bonus_issues_and_spin_offs_are_told_apart() {
        for (date, sides, want) in [
            (
                1_718_026_200,
                r#""numerator":10.0,"denominator":1.0"#,
                Some("10 for 1"),
            ),
            (
                1_730_087_100,
                r#""numerator":2.0,"denominator":1.0"#,
                Some("2 for 1"),
            ),
            (
                1_627_911_000,
                r#""numerator":1.0,"denominator":8.0"#,
                Some("1 for 8"),
            ),
            (
                1_672_842_600,
                r#""numerator":1281.0,"denominator":1000.0"#,
                None,
            ),
            (1_672_842_600, r#""splitRatio":"?""#, None),
        ] {
            let body = format!(
                r#"{{"chart":{{"result":[{{"meta":{{}},"events":{{"splits":{{"1":{{"date":{date},{sides}}}}}}}}}]}}}}"#
            );
            let page = parse_history_page(&body, &"GE".parse().unwrap(), "1d").unwrap();
            let [split] = &page.splits[..] else {
                panic!("{:?}", page.splits);
            };
            assert_eq!(split.ex_ns, date * 1_000_000_000);
            let ratio = split.ratio.map(|r| r.to_string());
            assert_eq!(ratio.as_deref(), want, "{sides}");
        }
    }

    const OPEN: i64 = 1_797_949_800; // 22 December 2026, 09:30 in New York.
    const CLOSE: i64 = OPEN + 23_400;
    const NEXT: i64 = OPEN + 86_400;

    /// AAPL as Yahoo listed it in the night after a session: the last close is missing.
    fn late(price: &str, priced: i64, (start, end): (i64, i64)) -> String {
        format!(
            r#"{{"chart":{{"result":[{{"meta":{{"gmtoffset":-18000,"regularMarketTime":{priced},
            "regularMarketPrice":{price},"fulldayPrice":341.88,"currentTradingPeriod":{{
            "regular":{{"start":{start},"end":{end}}}}}}},"timestamp":[{},{OPEN}],
            "indicators":{{"quote":[{{"open":[336.2,345.0249938964844],"high":[342.6,345.6000061035156],
            "low":[336.0,340.7200012207031],"close":[342.01,null],"volume":[39083800,32482204]}}]}}}}]}}}}"#,
            OPEN - 86_400
        )
    }

    fn unofficial(body: &str) -> Option<Bar> {
        let page = parse_history_page(body, &"AAPL".parse().unwrap(), "1d").unwrap();
        assert_eq!(page.bars.len(), 1, "never among the final bars");
        page.unofficial
    }

    #[test]
    fn a_missing_last_close_is_taken_from_the_finished_session() {
        let next = (NEXT, NEXT + 23_400);
        let bar = unofficial(&late("341.54", CLOSE + 1, next)).unwrap();
        assert_eq!(bar.close.as_decimal(), dec!(341.54));
        assert_eq!(bar.open_ts_ns, OPEN * 1_000_000_000);
        assert_eq!(bar.close_ts_ns, CLOSE * 1_000_000_000 - 1);
        assert_eq!(bar.volume, dec!(32482204));
        // Just after the end, before Yahoo moves on to the next session.
        assert!(unofficial(&late("341.54", CLOSE, (OPEN, CLOSE))).is_some());
        // A half day ends at 13:00; the evening after it shows the next full session.
        let noon = OPEN + 12_600;
        let end = |priced, period| {
            let bar = unofficial(&late("341.54", priced, period)).unwrap();
            assert_eq!(bar.open_ts_ns, OPEN * 1_000_000_000);
            (bar.close_ts_ns + 1) / 1_000_000_000
        };
        assert_eq!(end(noon + 1, (OPEN, noon)), noon);
        assert_eq!(end(noon + 1, next), noon);
        // The evening before a half day.
        assert_eq!(end(CLOSE + 1, (NEXT, NEXT + 12_600)), CLOSE);
        // A share whose last trade was at 15:20, or just after a half hour, does not tell when its
        // session ended.
        assert_eq!(end(CLOSE - 2_400, next), CLOSE);
        assert_eq!(end(CLOSE - 1_795, next), CLOSE);
        assert_eq!(end(CLOSE - 7_195, next), CLOSE);
        // Closes at the low and the high, which Yahoo rounds to 32 bits.
        let low = unofficial(&late("340.72", CLOSE, next)).unwrap();
        assert_eq!(low.close, low.low);
        assert!(unofficial(&late("345.6", CLOSE, next)).is_some());
    }

    #[test]
    fn the_hours_of_a_half_day_are_known_before_during_and_after_it() {
        let noon = OPEN + 12_600;
        for (last, close) in [(None, ""), (Some(OPEN + 60), "101"), (Some(noon), "102")] {
            let stamps = last.map_or(String::new(), |ts| format!(",{ts}"));
            let more = if close.is_empty() { "" } else { ",101" };
            let price = if close.is_empty() {
                String::new()
            } else {
                format!(",{close}")
            };
            let body = format!(
                r#"{{"chart":{{"result":[{{"meta":{{"currentTradingPeriod":{{"regular":{{"start":{OPEN},"end":{noon}}}}}}},
                "timestamp":[{}{stamps}],"indicators":{{"quote":[{{"open":[100{more}],"high":[110{more}],"low":[90{more}],
                "close":[100{price}],"volume":[1{more}]}}]}}}}]}}}}"#,
                OPEN - DAY_SECS
            );
            let body = body.replace("\"high\":[110,101]", "\"high\":[110,110]");
            let page = parse_history_page(&body, &"AAPL".parse().unwrap(), "1d").unwrap();
            assert_eq!(
                page.hours,
                Some((OPEN * 1_000_000_000, noon * 1_000_000_000))
            );
            let secs: Vec<_> = page
                .bars
                .iter()
                .map(|b| (b.close_ts_ns + 1 - b.open_ts_ns) / 1_000_000_000)
                .collect();
            assert_eq!(secs[0], 23_400, "the day before");
            assert_eq!(secs.get(1).copied(), last.map(|_| 12_600));
        }
    }

    #[test]
    fn a_download_on_a_half_day_does_not_shorten_the_days_before() {
        let hours = |symbol: &str, session_secs: i64, days_later: i64| {
            let opens: Vec<i64> = (0..4).map(|day| OPEN + day * DAY_SECS).collect();
            let start = OPEN + (3 + days_later) * DAY_SECS;
            let body = format!(
                r#"{{"chart":{{"result":[{{"meta":{{"currentTradingPeriod":{{"regular":{{"start":{start},"end":{}}}}}}},
                "timestamp":{opens:?},"indicators":{{"quote":[{{"open":[1,1,1,1],"high":[1,1,1,1],"low":[1,1,1,1],
                "close":[1,1,1,1],"volume":[1,1,1,1]}}]}}}}]}}}}"#,
                start + session_secs
            );
            let page = parse_history_page(&body, &symbol.parse().unwrap(), "1d").unwrap();
            let end = start + session_secs;
            let said = page
                .hours
                .map(|(a, b)| (a / 1_000_000_000, b / 1_000_000_000));
            assert_eq!(said, Some((start, end)));
            let secs = |b: &Bar| (b.close_ts_ns + 1 - b.open_ts_ns) / 1_000_000_000;
            page.bars.iter().map(secs).collect::<Vec<_>>()
        };
        assert_eq!(hours("AAPL", 12_600, 1), [23_400; 4]);
        assert_eq!(hours("AAPL", 23_400, 1), [23_400; 4]);
        // An older page of a long history.
        assert_eq!(hours("AAPL", 12_600, 300), [23_400; 4]);
        assert_eq!(hours("RELIANCE.NS", 12_600, 1), [12_600; 4]);
    }

    #[test]
    fn a_sydney_day_without_its_close_keeps_the_open_of_its_session() {
        // 23 December opened at 23:00 UTC the evening before; its last trade was at 05:14:55 UTC.
        let (open, live) = (1_797_980_400_i64, 1_798_002_895_i64);
        let page = |before: &str, rows: &str| {
            format!(
                r#"{{"chart":{{"result":[{{"meta":{{"gmtoffset":39600,"regularMarketTime":{live},"regularMarketPrice":59,
                "currentTradingPeriod":{{"regular":{{"start":{},"end":{}}}}}}},"timestamp":[{before}{live}],
                "indicators":{{"quote":[{{"open":[{rows}58],"high":[{rows}60],"low":[{rows}57],"close":[{rows}null],"volume":[{rows}1]}}]}}}}]}}}}"#,
                open + DAY_SECS,
                open + DAY_SECS + 22_200
            )
        };
        let bhp: InstrumentId = "BHP.AX".parse().unwrap();
        let day = |body: &str| parse_history_page(body, &bhp, "1d").unwrap().unofficial;
        let bar = day(&page(&format!("{open},"), "null,")).unwrap();
        assert_eq!(bar.open_ts_ns, open * 1_000_000_000);
        let text = crate::history::unofficial_text(&bar);
        assert!(text.contains("on 2026-12-23 is not"), "{text}");
        // Without the row at its open, nobody knows which session the last trade belongs to.
        assert_eq!(day(&page("", "")), None);
    }

    /// 24 December 2026 in Mumbai. The hours are Yahoo's, which know nothing of the closing auction; its last
    /// price came at 15:38.
    #[test]
    fn an_indian_day_waits_for_the_closing_auction_and_the_delay_of_the_prices() {
        const OPEN: i64 = 1_798_083_900;
        const END: i64 = OPEN + 22_500;
        let page = |symbol: &str, close: &str, priced: i64, start: i64| {
            let body = format!(
                r#"{{"chart":{{"result":[{{"meta":{{"gmtoffset":19800,"regularMarketTime":{priced},"regularMarketPrice":104,
                "currentTradingPeriod":{{"regular":{{"start":{start},"end":{}}}}}}},"timestamp":[{},{OPEN}],
                "indicators":{{"quote":[{{"open":[100,101],"high":[110,111],"low":[90,91],"close":[102,{close}],"volume":[5,5]}}]}}}}]}}}}"#,
                start + 22_500,
                OPEN - DAY_SECS
            );
            parse_history_page(&body, &symbol.parse().unwrap(), "1d").unwrap()
        };
        let evening = OPEN + 10 * 3_600;
        for (now, close, priced, start, kept) in [
            // 15:31, 15:39 and 15:59: the price of normal trading, or one of the auction that may not be the last.
            (END + 60, "103", END - 1, OPEN, false),
            (END + 60, "null", END, OPEN, false),
            (END + 540, "103.5", END + 480, OPEN, false),
            (END + 1_740, "null", END + 480, OPEN, false),
            // 16:01 and the evening, when Yahoo already names the next session.
            (END + 1_860, "104", END + 480, OPEN, true),
            (END + 1_860, "null", END + 480, OPEN, true),
            (evening, "104", END + 480, OPEN + DAY_SECS, true),
            (evening, "null", END + 480, OPEN + DAY_SECS, true),
        ] {
            for symbol in ["INFY.NS", "INFY.BO", "^NSEI"] {
                let mut page = page(symbol, close, priced, start);
                keep_final_days(&mut page, &symbol.parse().unwrap(), now * 1_000_000_000);
                assert_eq!(page.bars[0].close.as_decimal(), dec!(102), "the day before");
                let day = page.bars.get(1).or(page.unofficial.as_ref());
                let day = day.map(|b| b.close.as_decimal());
                assert_eq!(day, kept.then_some(dec!(104)), "{symbol} {now} {close}");
            }
        }
        // New York has its close at once, as before.
        let mut page = page("AAPL", "103", END, OPEN);
        keep_final_days(&mut page, &"AAPL".parse().unwrap(), END * 1_000_000_000);
        assert_eq!(page.bars.len(), 2);
    }

    #[test]
    fn a_missing_close_stays_missing_when_anything_does_not_fit() {
        let (today, next) = ((OPEN, CLOSE), (NEXT, NEXT + 23_400));
        let none = |body: &str| assert_eq!(unofficial(body), None, "{body}");
        none(&late("341.54", CLOSE - 1, today)); // still trading
        none(&late("345.61", CLOSE, next)); // outside the day's range
        none(&late("340.71", CLOSE, next));
        none(&late("341.54", NEXT + 60, next)); // the next session has begun
        none(&late("341.54", NEXT + 23_400, next)); // or ended
        none(&late("341.54", CLOSE, (OPEN - 86_400, CLOSE - 86_400))); // hours of the day before
        let body = late("341.54", CLOSE, next);
        for part in ["\"gmtoffset\":-18000,", "\"regularMarketPrice\":341.54,"] {
            none(&body.replace(part, ""));
        }
        none(&body.replace("345.0249938964844", "null"));
        // Only the newest day: an older one without its close is left out as before.
        let older = body.replace("[342.01,null]", "[null,341.5]").replace(
            &format!("\"regularMarketTime\":{CLOSE}"),
            &format!("\"regularMarketTime\":{}", CLOSE - 86_400),
        );
        none(&older);
    }
}
