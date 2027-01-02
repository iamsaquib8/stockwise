//! Groww Trade API v1 connector (written from <https://groww.in/trade-api/docs>).
//!
//! Public use in StockWise is read-only. The [`ExecutionVenue`] implementation is kept
//! library-only to match [`super::ZerodhaVenue`] (no CLI or MCP order caller).
//!
//! Live-data notes:
//! - Groww's documented live-data rate limit is 10 requests/second (`RATE_LIMIT_PACE`).
//! - Option chain endpoint for follow-up `DerivativeFeed` wiring (`feat/734-options-chain`):
//!   `GET /v1/option-chain/exchange/{exchange}/underlying/{underlying_symbol}`
//!   (optional `expiry_date` query param; returns `CE`/`PE` strikes with `ltp`,
//!   `open_interest`, `volume`, and Greeks such as `delta`).
//! - All REST endpoints require `Authorization: Bearer {access_token}` and
//!   `X-API-VERSION: 1.0`. Live Trade API access requires an active Groww Trade API
//!   subscription (₹499/mo + GST).

use crate::http::{
    DEFAULT_TIMEOUT_SECS, build_http_client, map_reqwest_error, now_ts_ns, parse_decimal_str,
    parse_decimal_value, parse_optional_price, parse_price_value, read_checked_body,
};
use crate::secrets::Secret;
use crate::traits::{ExecutionVenue, VenueError};
use async_trait::async_trait;
use reqwest::Client;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;
use stockwise_types::{
    BookLevel, Currency, ExecutionEvent, InstrumentId, Lot, Money, OrderBookL2, OrderIntent,
    OrderType, Position, Price, Qty, Side, TimeInForce,
};

/// Default Groww Trade API REST base URL.
pub const DEFAULT_BASE_URL: &str = "https://api.groww.in";

/// Default Groww master instruments CSV URL.
pub const DEFAULT_INSTRUMENTS_CSV_URL: &str =
    "https://growwapi-assets.groww.in/instruments/instrument.csv";

/// Required Groww API version header value.
pub const API_VERSION: &str = "1.0";

/// Documented maximum requests per second for Groww live-data endpoints.
pub const MAX_RPS: u32 = 10;

/// Minimum pacing interval between consecutive live-data requests (10 rps).
pub const RATE_LIMIT_PACE: Duration = Duration::from_millis(100);

/// Groww Trade API credentials stored in the OS keyring under `venue:groww`.
#[derive(Clone, Deserialize)]
pub struct GrowwCredentials {
    /// Daily Groww Trade API access token (expires daily at 06:00 IST).
    pub access_token: Secret,
}

impl GrowwCredentials {
    /// Validate that `access_token` is non-empty and not a placeholder.
    pub fn validate(&self) -> Result<(), VenueError> {
        if !self.access_token.is_real() {
            return Err(VenueError::AuthMissing("groww".to_string()));
        }
        Ok(())
    }
}

impl fmt::Debug for GrowwCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GrowwCredentials")
            .field("access_token", &self.access_token)
            .finish()
    }
}

/// Long-term equity holding from `GET /v1/holdings/user`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrowwHolding {
    pub isin: String,
    pub trading_symbol: String,
    pub quantity: Decimal,
    pub average_price: Decimal,
    pub pledge_quantity: Decimal,
    pub demat_locked_quantity: Decimal,
    pub groww_locked_quantity: Decimal,
    pub repledge_quantity: Decimal,
    pub t1_quantity: Decimal,
    pub demat_free_quantity: Decimal,
    pub corporate_action_additional_quantity: Decimal,
    pub active_demat_transfer_quantity: Decimal,
}

/// Active position row from `GET /v1/positions/user`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrowwPosition {
    pub trading_symbol: String,
    pub exchange: String,
    pub segment: String,
    pub product: String,
    pub symbol_isin: Option<String>,
    pub quantity: Decimal,
    pub net_price: Option<Decimal>,
    pub credit_quantity: Decimal,
    pub credit_price: Option<Decimal>,
    pub debit_quantity: Decimal,
    pub debit_price: Option<Decimal>,
    pub realised_pnl: Decimal,
}

/// User margin snapshot from `GET /v1/margins/detail/user`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrowwMargin {
    pub clear_cash: Decimal,
    pub net_margin_used: Decimal,
    pub brokerage_and_charges: Decimal,
    pub collateral_used: Decimal,
    pub collateral_available: Decimal,
    pub adhoc_margin: Decimal,
    pub cnc_balance_available: Option<Decimal>,
    pub mis_balance_available: Option<Decimal>,
    pub net_equity_margin_used: Option<Decimal>,
    pub net_fno_margin_used: Option<Decimal>,
}

/// OHLC snapshot from `GET /v1/live-data/quote` or `GET /v1/live-data/ohlc`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GrowwOhlc {
    pub open: Option<Decimal>,
    pub high: Option<Decimal>,
    pub low: Option<Decimal>,
    pub close: Option<Decimal>,
}

/// Single market-depth level inside a Groww quote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GrowwDepthLevel {
    pub price: Decimal,
    pub quantity: Decimal,
}

/// Full live market quote from `GET /v1/live-data/quote`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrowwQuote {
    pub last_price: Price,
    pub average_price: Option<Decimal>,
    pub bid_price: Option<Decimal>,
    pub bid_quantity: Option<Decimal>,
    pub offer_price: Option<Decimal>,
    pub offer_quantity: Option<Decimal>,
    pub day_change: Option<Decimal>,
    pub day_change_perc: Option<Decimal>,
    pub upper_circuit_limit: Option<Decimal>,
    pub lower_circuit_limit: Option<Decimal>,
    pub ohlc: GrowwOhlc,
    /// Up to 5 buy (bid) depth levels as reported by Groww.
    pub depth_buy: Vec<GrowwDepthLevel>,
    /// Up to 5 sell (ask) depth levels as reported by Groww.
    pub depth_sell: Vec<GrowwDepthLevel>,
    pub volume: Option<Decimal>,
    pub open_interest: Option<Decimal>,
    pub last_trade_quantity: Option<Decimal>,
    pub last_trade_time_ms: Option<i64>,
    pub implied_volatility: Option<Decimal>,
    pub week_52_high: Option<Decimal>,
    pub week_52_low: Option<Decimal>,
}

impl GrowwQuote {
    /// Convert the quote's 5-level `depth` into an exact-`Decimal` [`OrderBookL2`].
    ///
    /// Zero-price placeholder levels (sometimes returned when a depth slot is empty) are skipped.
    pub fn to_order_book_l2(
        &self,
        instrument: InstrumentId,
        ts_ns: i64,
    ) -> Result<OrderBookL2, VenueError> {
        let map_side = |levels: &[GrowwDepthLevel]| -> Result<Vec<BookLevel>, VenueError> {
            let mut out = Vec::with_capacity(levels.len().min(5));
            for level in levels.iter().take(5) {
                if level.price <= Decimal::ZERO {
                    continue;
                }
                if level.quantity < Decimal::ZERO {
                    return Err(VenueError::Parse(format!(
                        "groww depth negative quantity {}",
                        level.quantity
                    )));
                }
                let price = Price::try_new(level.price)
                    .map_err(|e| VenueError::Parse(format!("groww depth price: {e}")))?;
                out.push(BookLevel {
                    price,
                    qty: Qty::new(level.quantity),
                });
            }
            Ok(out)
        };
        Ok(OrderBookL2 {
            instrument,
            ts_ns,
            bids: map_side(&self.depth_buy)?,
            asks: map_side(&self.depth_sell)?,
        })
    }
}

/// Historical OHLCV candle from `GET /v1/historical/candle/range`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrowwCandle {
    pub ts_secs: i64,
    pub open: Price,
    pub high: Price,
    pub low: Price,
    pub close: Price,
    pub volume: Decimal,
}

/// Master instrument row parsed from `instrument.csv`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrowwInstrument {
    pub exchange: String,
    pub exchange_token: String,
    pub trading_symbol: String,
    pub groww_symbol: String,
    pub name: String,
    pub instrument_type: String,
    pub segment: String,
    pub lot_size: Option<i64>,
    pub expiry_date: Option<String>,
    pub strike_price: Option<Decimal>,
    pub tick_size: Option<Decimal>,
}

fn redact_token(text: &str, token: &str) -> String {
    if token.is_empty() {
        return text.to_string();
    }
    text.replace(token, "[REDACTED]")
}

fn extract_payload(body: &str, context: &str, token: &str) -> Result<Value, VenueError> {
    let val: Value = serde_json::from_str(body)
        .map_err(|e| VenueError::Parse(format!("groww {context}: {e}")))?;
    match val.get("status").and_then(Value::as_str) {
        Some("SUCCESS") => val
            .get("payload")
            .cloned()
            .ok_or_else(|| VenueError::Parse(format!("groww {context} missing payload"))),
        Some("FAILURE") => {
            let code = val
                .pointer("/error/code")
                .and_then(Value::as_str)
                .unwrap_or("UNKNOWN");
            let msg = val
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("request failed");
            Err(VenueError::Rejected {
                venue: "groww".to_string(),
                reason: redact_token(&format!("{code}: {msg}"), token),
            })
        }
        other => Err(VenueError::Parse(format!(
            "groww {context} unexpected status: {other:?}"
        ))),
    }
}

fn opt_decimal(obj: &Value, key: &str) -> Result<Option<Decimal>, VenueError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => Ok(Some(parse_decimal_value(v, key)?)),
    }
}

fn decimal_or_zero(obj: &Value, key: &str) -> Result<Decimal, VenueError> {
    Ok(opt_decimal(obj, key)?.unwrap_or(Decimal::ZERO))
}

/// Parse `GET /v1/holdings/user` response JSON.
pub fn parse_holdings_response(body: &str) -> Result<Vec<GrowwHolding>, VenueError> {
    let payload = extract_payload(body, "holdings", "")?;
    let rows = payload
        .get("holdings")
        .and_then(Value::as_array)
        .ok_or_else(|| VenueError::Parse("groww holdings missing payload.holdings".to_string()))?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let isin = row
            .get("isin")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let trading_symbol = row
            .get("trading_symbol")
            .and_then(Value::as_str)
            .ok_or_else(|| VenueError::Parse("groww holding missing trading_symbol".to_string()))?
            .to_string();
        out.push(GrowwHolding {
            isin,
            trading_symbol,
            quantity: decimal_or_zero(row, "quantity")?,
            average_price: decimal_or_zero(row, "average_price")?,
            pledge_quantity: decimal_or_zero(row, "pledge_quantity")?,
            demat_locked_quantity: decimal_or_zero(row, "demat_locked_quantity")?,
            groww_locked_quantity: decimal_or_zero(row, "groww_locked_quantity")?,
            repledge_quantity: decimal_or_zero(row, "repledge_quantity")?,
            t1_quantity: decimal_or_zero(row, "t1_quantity")?,
            demat_free_quantity: decimal_or_zero(row, "demat_free_quantity")?,
            corporate_action_additional_quantity: decimal_or_zero(
                row,
                "corporate_action_additional_quantity",
            )?,
            active_demat_transfer_quantity: decimal_or_zero(row, "active_demat_transfer_quantity")?,
        });
    }
    Ok(out)
}

/// Parse `GET /v1/positions/user` response JSON.
pub fn parse_positions_raw_response(body: &str) -> Result<Vec<GrowwPosition>, VenueError> {
    let payload = extract_payload(body, "positions", "")?;
    let rows = payload
        .get("positions")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            VenueError::Parse("groww positions missing payload.positions".to_string())
        })?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let trading_symbol = row
            .get("trading_symbol")
            .and_then(Value::as_str)
            .ok_or_else(|| VenueError::Parse("groww position missing trading_symbol".to_string()))?
            .to_string();
        let exchange = row
            .get("exchange")
            .and_then(Value::as_str)
            .unwrap_or("NSE")
            .to_string();
        let segment = row
            .get("segment")
            .and_then(Value::as_str)
            .unwrap_or("CASH")
            .to_string();
        let product = row
            .get("product")
            .and_then(Value::as_str)
            .unwrap_or("CNC")
            .to_string();
        let symbol_isin = row
            .get("symbol_isin")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let quantity = parse_decimal_value(
            row.get("quantity")
                .ok_or_else(|| VenueError::Parse("groww position missing quantity".to_string()))?,
            "quantity",
        )?;
        out.push(GrowwPosition {
            trading_symbol,
            exchange,
            segment,
            product,
            symbol_isin,
            quantity,
            net_price: opt_decimal(row, "net_price")?,
            credit_quantity: decimal_or_zero(row, "credit_quantity")?,
            credit_price: opt_decimal(row, "credit_price")?,
            debit_quantity: decimal_or_zero(row, "debit_quantity")?,
            debit_price: opt_decimal(row, "debit_price")?,
            realised_pnl: decimal_or_zero(row, "realised_pnl")?,
        });
    }
    Ok(out)
}

/// Convert [`GrowwPosition`] rows into StockWise [`Position`] values (INR, skipping zero qty).
pub fn positions_to_domain(rows: &[GrowwPosition]) -> Result<Vec<Position>, VenueError> {
    let ts_ns = now_ts_ns();
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        if row.quantity.is_zero() {
            continue;
        }
        let instrument = InstrumentId::try_new(&row.exchange, &row.trading_symbol)
            .map_err(|e| VenueError::Parse(format!("groww position symbol: {e}")))?;
        let mut pos = Position::new(instrument, Currency::INR, Decimal::ONE);
        if let Some(net_price) = row.net_price
            && net_price > Decimal::ZERO
        {
            let unit_cost = Price::try_new(net_price)
                .map_err(|e| VenueError::Parse(format!("groww position net_price: {e}")))?;
            pos.lots.push(Lot {
                qty: Qty::new(row.quantity),
                unit_cost,
                fee: Decimal::ZERO,
                opened_ts_ns: ts_ns,
            });
        }
        out.push(pos);
    }
    Ok(out)
}

/// Parse `GET /v1/margins/detail/user` response JSON.
pub fn parse_margins_response(body: &str) -> Result<GrowwMargin, VenueError> {
    let payload = extract_payload(body, "margins", "")?;
    let clear_cash = parse_decimal_value(
        payload
            .get("clear_cash")
            .ok_or_else(|| VenueError::Parse("groww margins missing clear_cash".to_string()))?,
        "clear_cash",
    )?;
    let eq = payload.get("equity_margin_details");
    let fno = payload.get("fno_margin_details");
    Ok(GrowwMargin {
        clear_cash,
        net_margin_used: decimal_or_zero(&payload, "net_margin_used")?,
        brokerage_and_charges: decimal_or_zero(&payload, "brokerage_and_charges")?,
        collateral_used: decimal_or_zero(&payload, "collateral_used")?,
        collateral_available: decimal_or_zero(&payload, "collateral_available")?,
        adhoc_margin: decimal_or_zero(&payload, "adhoc_margin")?,
        cnc_balance_available: eq
            .map(|e| opt_decimal(e, "cnc_balance_available"))
            .transpose()?
            .flatten(),
        mis_balance_available: eq
            .map(|e| opt_decimal(e, "mis_balance_available"))
            .transpose()?
            .flatten(),
        net_equity_margin_used: eq
            .map(|e| opt_decimal(e, "net_equity_margin_used"))
            .transpose()?
            .flatten(),
        net_fno_margin_used: fno
            .map(|e| opt_decimal(e, "net_fno_margin_used"))
            .transpose()?
            .flatten(),
    })
}

fn parse_ohlc_obj(obj: &Value) -> Result<GrowwOhlc, VenueError> {
    Ok(GrowwOhlc {
        open: opt_decimal(obj, "open")?,
        high: opt_decimal(obj, "high")?,
        low: opt_decimal(obj, "low")?,
        close: opt_decimal(obj, "close")?,
    })
}

fn parse_depth_side(payload: &Value, pointer: &str) -> Result<Vec<GrowwDepthLevel>, VenueError> {
    let Some(arr) = payload.pointer(pointer).and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(arr.len().min(5));
    for item in arr.iter().take(5) {
        let price = decimal_or_zero(item, "price")?;
        let quantity = decimal_or_zero(item, "quantity")?;
        out.push(GrowwDepthLevel { price, quantity });
    }
    Ok(out)
}

/// Parse `GET /v1/live-data/quote` response JSON.
pub fn parse_quote_response(body: &str) -> Result<GrowwQuote, VenueError> {
    let payload = extract_payload(body, "quote", "")?;
    let last_price = parse_price_value(
        payload
            .get("last_price")
            .ok_or_else(|| VenueError::Parse("groww quote missing last_price".to_string()))?,
        "last_price",
    )?;
    let ohlc = match payload.get("ohlc") {
        Some(obj) if obj.is_object() => parse_ohlc_obj(obj)?,
        _ => GrowwOhlc::default(),
    };
    let last_trade_time_ms = payload.get("last_trade_time").and_then(Value::as_i64);
    Ok(GrowwQuote {
        last_price,
        average_price: opt_decimal(&payload, "average_price")?,
        bid_price: opt_decimal(&payload, "bid_price")?,
        bid_quantity: opt_decimal(&payload, "bid_quantity")?,
        offer_price: opt_decimal(&payload, "offer_price")?,
        offer_quantity: opt_decimal(&payload, "offer_quantity")?,
        day_change: opt_decimal(&payload, "day_change")?,
        day_change_perc: opt_decimal(&payload, "day_change_perc")?,
        upper_circuit_limit: opt_decimal(&payload, "upper_circuit_limit")?,
        lower_circuit_limit: opt_decimal(&payload, "lower_circuit_limit")?,
        ohlc,
        depth_buy: parse_depth_side(&payload, "/depth/buy")?,
        depth_sell: parse_depth_side(&payload, "/depth/sell")?,
        volume: opt_decimal(&payload, "volume")?,
        open_interest: opt_decimal(&payload, "open_interest")?,
        last_trade_quantity: opt_decimal(&payload, "last_trade_quantity")?,
        last_trade_time_ms,
        implied_volatility: opt_decimal(&payload, "implied_volatility")?,
        week_52_high: opt_decimal(&payload, "week_52_high")?,
        week_52_low: opt_decimal(&payload, "week_52_low")?,
    })
}

/// Parse `GET /v1/live-data/ltp` response JSON into `{exchange_symbol -> Decimal}`.
pub fn parse_ltp_response(body: &str) -> Result<BTreeMap<String, Decimal>, VenueError> {
    let payload = extract_payload(body, "ltp", "")?;
    let obj = payload
        .as_object()
        .ok_or_else(|| VenueError::Parse("groww ltp payload must be an object".to_string()))?;
    let mut out = BTreeMap::new();
    for (symbol, value) in obj {
        out.insert(symbol.clone(), parse_decimal_value(value, symbol)?);
    }
    Ok(out)
}

/// Parse `GET /v1/live-data/ohlc` response JSON into `{exchange_symbol -> GrowwOhlc}`.
pub fn parse_ohlc_response(body: &str) -> Result<BTreeMap<String, GrowwOhlc>, VenueError> {
    let payload = extract_payload(body, "ohlc", "")?;
    let obj = payload
        .as_object()
        .ok_or_else(|| VenueError::Parse("groww ohlc payload must be an object".to_string()))?;
    let mut out = BTreeMap::new();
    for (symbol, value) in obj {
        if let Some(s) = value.as_str() {
            let parsed: Value = serde_json::from_str(s)
                .map_err(|e| VenueError::Parse(format!("groww ohlc '{symbol}': {e}")))?;
            out.insert(symbol.clone(), parse_ohlc_obj(&parsed)?);
        } else {
            out.insert(symbol.clone(), parse_ohlc_obj(value)?);
        }
    }
    Ok(out)
}

/// Parse `GET /v1/historical/candle/range` response JSON.
pub fn parse_candles_response(body: &str) -> Result<Vec<GrowwCandle>, VenueError> {
    let payload = extract_payload(body, "candles", "")?;
    let rows = payload
        .get("candles")
        .and_then(Value::as_array)
        .ok_or_else(|| VenueError::Parse("groww candles missing payload.candles".to_string()))?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let arr = row
            .as_array()
            .ok_or_else(|| VenueError::Parse("groww candle row must be an array".to_string()))?;
        if arr.len() < 6 {
            return Err(VenueError::Parse(format!(
                "groww candle row expected 6 elements, got {}",
                arr.len()
            )));
        }
        let ts_secs = arr[0]
            .as_i64()
            .ok_or_else(|| VenueError::Parse("groww candle ts must be integer".to_string()))?;
        out.push(GrowwCandle {
            ts_secs,
            open: parse_price_value(&arr[1], "open")?,
            high: parse_price_value(&arr[2], "high")?,
            low: parse_price_value(&arr[3], "low")?,
            close: parse_price_value(&arr[4], "close")?,
            volume: parse_decimal_value(&arr[5], "volume")?,
        });
    }
    Ok(out)
}

/// Split a single RFC-4180 CSV line honoring double-quoted fields and escaped `""`.
fn split_csv_line(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' if in_quotes && chars.peek() == Some(&'"') => {
                current.push('"');
                chars.next();
            }
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                fields.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }
    fields.push(current);
    fields
}

/// Parse Groww's master `instrument.csv` payload into structured [`GrowwInstrument`] rows.
pub fn parse_instruments_csv(csv: &str) -> Result<Vec<GrowwInstrument>, VenueError> {
    let mut lines = csv
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.trim().is_empty());
    let Some(header_line) = lines.next() else {
        return Err(VenueError::Parse(
            "groww instrument.csv is empty".to_string(),
        ));
    };
    let headers: BTreeMap<String, usize> = split_csv_line(header_line)
        .into_iter()
        .enumerate()
        .map(|(i, h)| (h.trim().to_ascii_lowercase(), i))
        .collect();
    let require_col = |name: &str| {
        headers.get(name).copied().ok_or_else(|| {
            VenueError::Parse(format!("groww instrument.csv missing column '{name}'"))
        })
    };
    let col_exchange = require_col("exchange")?;
    let col_token = require_col("exchange_token")?;
    let col_symbol = require_col("trading_symbol")?;
    let col_groww = headers.get("groww_symbol").copied();
    let col_name = headers.get("name").copied();
    let col_type = headers.get("instrument_type").copied();
    let col_segment = headers.get("segment").copied();
    let col_lot = headers.get("lot_size").copied();
    let col_expiry = headers.get("expiry_date").copied();
    let col_strike = headers.get("strike_price").copied();
    let col_tick = headers.get("tick_size").copied();

    let mut out = Vec::new();
    for line in lines {
        let cols = split_csv_line(line);
        let get = |idx: usize| cols.get(idx).map(|s| s.trim()).unwrap_or("");
        let opt = |idx: Option<usize>| idx.map(get).filter(|s| !s.is_empty());
        let trading_symbol = get(col_symbol);
        if trading_symbol.is_empty() {
            continue;
        }
        let lot_size = opt(col_lot).and_then(|s| s.parse::<i64>().ok());
        let strike_price = opt(col_strike)
            .map(|s| parse_decimal_str(s, "strike_price"))
            .transpose()?;
        let tick_size = opt(col_tick)
            .map(|s| parse_decimal_str(s, "tick_size"))
            .transpose()?;
        out.push(GrowwInstrument {
            exchange: get(col_exchange).to_string(),
            exchange_token: get(col_token).to_string(),
            trading_symbol: trading_symbol.to_string(),
            groww_symbol: opt(col_groww).unwrap_or_default().to_string(),
            name: opt(col_name).unwrap_or_default().to_string(),
            instrument_type: opt(col_type).unwrap_or_default().to_string(),
            segment: opt(col_segment).unwrap_or("CASH").to_string(),
            lot_size,
            expiry_date: opt(col_expiry).map(ToString::to_string),
            strike_price,
            tick_size,
        });
    }
    Ok(out)
}

/// Sanitize a client order ID into Groww's `order_reference_id` format:
/// 8..=20 alphanumeric characters with at most two hyphens.
fn order_reference_id(id: &str) -> String {
    let mut out = String::with_capacity(20);
    let mut hyphens = 0usize;
    for ch in id.chars() {
        if out.len() >= 20 {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else if ch == '-' && hyphens < 2 {
            out.push('-');
            hyphens += 1;
        }
    }
    while out.len() < 8 {
        out.push('0');
    }
    out
}

/// Build JSON body for `POST /v1/order/create` (library-only; no CLI/MCP caller).
pub fn build_submit_body(intent: &OrderIntent) -> Result<Value, VenueError> {
    intent.validate().map_err(|e| VenueError::Rejected {
        venue: "groww".into(),
        reason: e.to_string(),
    })?;
    let OrderIntent::Submit {
        client_order_id,
        instrument,
        side,
        qty,
        order_type,
        tif,
    } = intent
    else {
        return Err(VenueError::Unsupported(
            "groww submit expects OrderIntent::Submit".to_string(),
        ));
    };

    let exchange = match instrument.venue() {
        "NSE" => "NSE",
        "BSE" => "BSE",
        other => {
            return Err(VenueError::Unsupported(format!(
                "groww exchange '{other}' is not supported (expected NSE or BSE)"
            )));
        }
    };
    let transaction_type = match side {
        Side::Buy => "BUY",
        Side::Sell => "SELL",
    };
    let validity = match tif {
        TimeInForce::Day => "DAY",
        TimeInForce::Ioc => "IOC",
        other => {
            return Err(VenueError::Unsupported(format!(
                "groww time-in-force '{other:?}' is not supported (expected Day or Ioc)"
            )));
        }
    };
    let qty_int = super::checked_integer_qty("groww", qty)?;
    let mut body = json!({
        "trading_symbol": instrument.symbol(),
        "quantity": qty_int,
        "validity": validity,
        "exchange": exchange,
        "segment": "CASH",
        "product": "CNC",
        "transaction_type": transaction_type,
        "order_reference_id": order_reference_id(client_order_id),
    });
    match order_type {
        OrderType::Market => {
            body["order_type"] = json!("MARKET");
        }
        OrderType::Limit { price } => {
            body["order_type"] = json!("LIMIT");
            body["price"] = json!(price.as_decimal().to_string());
        }
        OrderType::Stop { trigger } => {
            body["order_type"] = json!("SL_M");
            body["trigger_price"] = json!(trigger.as_decimal().to_string());
        }
        OrderType::StopLimit { trigger, limit } => {
            body["order_type"] = json!("SL");
            body["trigger_price"] = json!(trigger.as_decimal().to_string());
            body["price"] = json!(limit.as_decimal().to_string());
        }
    }
    let _ = parse_optional_price; // keep import clean if helpers evolve
    Ok(body)
}

/// Parse `POST /v1/order/create` JSON response.
pub fn parse_order_response(
    body: &str,
    client_order_id: &str,
) -> Result<ExecutionEvent, VenueError> {
    let val: Value =
        serde_json::from_str(body).map_err(|e| VenueError::Parse(format!("groww order: {e}")))?;
    if val.get("status").and_then(Value::as_str) == Some("FAILURE") {
        let reason = val
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("groww order rejected")
            .to_string();
        return Ok(ExecutionEvent::Rejected {
            client_order_id: client_order_id.to_string(),
            reason,
        });
    }
    let venue_order_id = val
        .pointer("/payload/groww_order_id")
        .and_then(Value::as_str)
        .ok_or_else(|| VenueError::Parse("groww order missing payload.groww_order_id".to_string()))?
        .to_string();
    Ok(ExecutionEvent::Accepted {
        client_order_id: client_order_id.to_string(),
        venue_order_id,
    })
}

/// Parse `POST /v1/order/cancel` JSON response.
pub fn parse_cancel_response(
    body: &str,
    client_order_id: &str,
) -> Result<ExecutionEvent, VenueError> {
    let val: Value =
        serde_json::from_str(body).map_err(|e| VenueError::Parse(format!("groww cancel: {e}")))?;
    match val.get("status").and_then(Value::as_str) {
        Some("SUCCESS") => Ok(ExecutionEvent::Cancelled {
            client_order_id: client_order_id.to_string(),
        }),
        Some("FAILURE") => {
            let reason = val
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("groww cancel rejected")
                .to_string();
            Err(VenueError::Rejected {
                venue: "groww".to_string(),
                reason,
            })
        }
        _ => Err(VenueError::Parse(
            "groww cancel missing or unexpected status".to_string(),
        )),
    }
}

/// Groww Trade API v1 connector.
pub struct GrowwVenue {
    base_url: String,
    instruments_url: String,
    creds: GrowwCredentials,
    client: Client,
}

impl fmt::Debug for GrowwVenue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GrowwVenue")
            .field("base_url", &self.base_url)
            .field("instruments_url", &self.instruments_url)
            .field("creds", &self.creds)
            .finish()
    }
}

impl GrowwVenue {
    /// Construct a Groww venue targeting [`DEFAULT_BASE_URL`].
    pub fn new(creds: GrowwCredentials) -> Result<Self, VenueError> {
        Self::with_base_url(creds, DEFAULT_BASE_URL)
    }

    /// Construct a Groww venue targeting a custom base URL (e.g. an offline mock server).
    pub fn with_base_url(
        creds: GrowwCredentials,
        base_url: impl Into<String>,
    ) -> Result<Self, VenueError> {
        creds.validate()?;
        let base_url = base_url.into().trim_end_matches('/').to_string();
        if !base_url.starts_with("https://") && !base_url.starts_with("http://") {
            return Err(VenueError::Rejected {
                venue: "groww".to_string(),
                reason: "base URL must start with https:// or http://".to_string(),
            });
        }
        let client = build_http_client(DEFAULT_TIMEOUT_SECS)?;
        Ok(Self {
            base_url,
            instruments_url: DEFAULT_INSTRUMENTS_CSV_URL.to_string(),
            creds,
            client,
        })
    }

    /// Override the master `instrument.csv` URL (for offline mock tests).
    #[must_use]
    pub fn with_instruments_url(mut self, url: impl Into<String>) -> Self {
        self.instruments_url = url.into();
        self
    }

    /// Recommended minimum delay between consecutive live-data calls (10 rps).
    #[must_use]
    pub const fn pace(&self) -> Duration {
        RATE_LIMIT_PACE
    }

    fn auth_headers(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        req.header("Accept", "application/json")
            .header("X-API-VERSION", API_VERSION)
            .bearer_auth(self.creds.access_token.expose())
    }

    fn scrub_err(&self, err: VenueError) -> VenueError {
        let token = self.creds.access_token.expose();
        match err {
            VenueError::Http(msg) => VenueError::Http(redact_token(&msg, token)),
            VenueError::Parse(msg) => VenueError::Parse(redact_token(&msg, token)),
            VenueError::Rejected { venue, reason } => VenueError::Rejected {
                venue,
                reason: redact_token(&reason, token),
            },
            other => other,
        }
    }

    async fn get_body(&self, req: reqwest::RequestBuilder) -> Result<String, VenueError> {
        let resp = self
            .auth_headers(req)
            .send()
            .await
            .map_err(|e| self.scrub_err(map_reqwest_error("groww", e)))?;
        read_checked_body("groww", resp)
            .await
            .map_err(|e| self.scrub_err(e))
    }

    /// Fetch long-term demat holdings from `GET /v1/holdings/user`.
    pub async fn holdings(&self) -> Result<Vec<GrowwHolding>, VenueError> {
        let body = self
            .get_body(
                self.client
                    .get(format!("{}/v1/holdings/user", self.base_url)),
            )
            .await?;
        parse_holdings_response(&body).map_err(|e| self.scrub_err(e))
    }

    /// Fetch positions from `GET /v1/positions/user`, optionally filtered by `segment` (`CASH`/`FNO`).
    pub async fn positions_for_segment(
        &self,
        segment: Option<&str>,
    ) -> Result<Vec<GrowwPosition>, VenueError> {
        let mut req = self
            .client
            .get(format!("{}/v1/positions/user", self.base_url));
        if let Some(seg) = segment {
            req = req.query(&[("segment", seg)]);
        }
        let body = self.get_body(req).await?;
        parse_positions_raw_response(&body).map_err(|e| self.scrub_err(e))
    }

    /// Fetch margin details from `GET /v1/margins/detail/user`.
    pub async fn margins(&self) -> Result<GrowwMargin, VenueError> {
        let body = self
            .get_body(
                self.client
                    .get(format!("{}/v1/margins/detail/user", self.base_url)),
            )
            .await?;
        parse_margins_response(&body).map_err(|e| self.scrub_err(e))
    }

    /// Fetch a full quote (including 5-level market depth) from `GET /v1/live-data/quote`.
    pub async fn quote(
        &self,
        exchange: &str,
        segment: &str,
        trading_symbol: &str,
    ) -> Result<GrowwQuote, VenueError> {
        let req = self
            .client
            .get(format!("{}/v1/live-data/quote", self.base_url))
            .query(&[
                ("exchange", exchange),
                ("segment", segment),
                ("trading_symbol", trading_symbol),
            ]);
        let body = self.get_body(req).await?;
        parse_quote_response(&body).map_err(|e| self.scrub_err(e))
    }

    /// Fetch batch LTP snapshots from `GET /v1/live-data/ltp` (up to 50 `exchange_symbols`).
    pub async fn ltp(
        &self,
        segment: &str,
        exchange_symbols: &[&str],
    ) -> Result<BTreeMap<String, Decimal>, VenueError> {
        let joined = exchange_symbols.join(",");
        let req = self
            .client
            .get(format!("{}/v1/live-data/ltp", self.base_url))
            .query(&[("segment", segment), ("exchange_symbols", joined.as_str())]);
        let body = self.get_body(req).await?;
        parse_ltp_response(&body).map_err(|e| self.scrub_err(e))
    }

    /// Fetch batch OHLC snapshots from `GET /v1/live-data/ohlc` (up to 50 `exchange_symbols`).
    pub async fn ohlc(
        &self,
        segment: &str,
        exchange_symbols: &[&str],
    ) -> Result<BTreeMap<String, GrowwOhlc>, VenueError> {
        let joined = exchange_symbols.join(",");
        let req = self
            .client
            .get(format!("{}/v1/live-data/ohlc", self.base_url))
            .query(&[("segment", segment), ("exchange_symbols", joined.as_str())]);
        let body = self.get_body(req).await?;
        parse_ohlc_response(&body).map_err(|e| self.scrub_err(e))
    }

    /// Fetch historical OHLCV candles from `GET /v1/historical/candle/range`.
    ///
    /// Note: Groww also documents a newer `GET /v1/historical/candles` endpoint.
    pub async fn historical_candles(
        &self,
        exchange: &str,
        segment: &str,
        trading_symbol: &str,
        start_time: &str,
        end_time: &str,
        interval_in_minutes: u32,
    ) -> Result<Vec<GrowwCandle>, VenueError> {
        let interval = interval_in_minutes.to_string();
        let req = self
            .client
            .get(format!("{}/v1/historical/candle/range", self.base_url))
            .query(&[
                ("exchange", exchange),
                ("segment", segment),
                ("trading_symbol", trading_symbol),
                ("start_time", start_time),
                ("end_time", end_time),
                ("interval_in_minutes", interval.as_str()),
            ]);
        let body = self.get_body(req).await?;
        parse_candles_response(&body).map_err(|e| self.scrub_err(e))
    }

    /// Download and parse Groww's master `instrument.csv`.
    pub async fn fetch_instruments_csv(&self) -> Result<Vec<GrowwInstrument>, VenueError> {
        let resp = self
            .client
            .get(&self.instruments_url)
            .send()
            .await
            .map_err(|e| self.scrub_err(map_reqwest_error("groww", e)))?;
        let body = read_checked_body("groww", resp)
            .await
            .map_err(|e| self.scrub_err(e))?;
        parse_instruments_csv(&body)
    }
}

#[async_trait]
impl ExecutionVenue for GrowwVenue {
    fn id(&self) -> &str {
        "groww"
    }

    async fn submit(&self, intent: &OrderIntent) -> Result<ExecutionEvent, VenueError> {
        let payload = build_submit_body(intent)?;
        let resp = self
            .auth_headers(
                self.client
                    .post(format!("{}/v1/order/create", self.base_url)),
            )
            .json(&payload)
            .send()
            .await
            .map_err(|e| self.scrub_err(map_reqwest_error(self.id(), e)))?;
        let body = read_checked_body(self.id(), resp)
            .await
            .map_err(|e| self.scrub_err(e))?;
        parse_order_response(&body, intent.client_order_id()).map_err(|e| self.scrub_err(e))
    }

    async fn cancel(&self, client_order_id: &str) -> Result<ExecutionEvent, VenueError> {
        let payload = json!({
            "groww_order_id": client_order_id,
            "segment": "CASH",
        });
        let resp = self
            .auth_headers(
                self.client
                    .post(format!("{}/v1/order/cancel", self.base_url)),
            )
            .json(&payload)
            .send()
            .await
            .map_err(|e| self.scrub_err(map_reqwest_error(self.id(), e)))?;
        let body = read_checked_body(self.id(), resp)
            .await
            .map_err(|e| self.scrub_err(e))?;
        parse_cancel_response(&body, client_order_id).map_err(|e| self.scrub_err(e))
    }

    async fn positions(&self) -> Result<Vec<Position>, VenueError> {
        let rows = self.positions_for_segment(None).await?;
        positions_to_domain(&rows)
    }

    async fn balances(&self) -> Result<Vec<Money>, VenueError> {
        let margin = self.margins().await?;
        Ok(vec![Money::new(margin.clear_cash, Currency::INR)])
    }
}
